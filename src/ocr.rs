//! Определение убийцы по области чата L2 через ВСТРОЕННЫЙ Windows OCR
//! (Windows.Media.Ocr, WinRT). Всё распознавание идёт в оперативной памяти.
//!
//! Движок: дочерний PowerShell с WinRT-проекцией Windows PowerShell 5.1
//! (Windows.Storage.Streams → BitmapDecoder → OcrEngine.RecognizeAsync).
//! Кадр чата ПРЕДОБРАБАТЫВАЕТСЯ ЦЕЛИКОМ в Rust ([`preprocess_bgra`] +
//! [`upscale_and_pad`]): grayscale по B,G,R (alpha не учитывается, на выходе
//! alpha=255), авто-инверсия по медиане (тёмный фон -> светлый, текст
//! тёмный), растяжка контраста по перцентилям p0.1..медиана на 0..255,
//! апскейл мелкого текста в 2-3 раза (пропорции сохраняются, лимит ~2600 px)
//! и белое поле (padding 16 px). Если после предобработки не-белых пикселей
//! <1% — кадр в OCR не отдаётся, возвращается ошибка «Предобработка стёрла
//! текст». Это быстро (единицы мс); посимвольный цикл в PowerShell давал ~5 с
//! на кроп ~1 млн px и ловил таймаут 6 с.
//!
//! БЕЗ ЗАПИСИ НА ДИСК: кадр кодируется в 24-бит BMP прямо в `Vec<u8>`
//! ([`encode_bmp`]) и передаётся в дочерний PowerShell через **stdin**
//! (промежуточный поток — только `InMemoryRandomAccessStream`, никаких
//! файлов). Сам скрипт передаётся через `-EncodedCommand` (base64 UTF-16LE
//! маленького bootstrap-загрузчика), поэтому .ps1 на диск НЕ пишется.
//! WinRT-декодер (WIC) читает BMP из памяти → OcrEngine.RecognizeAsync →
//! распознанный текст в stdout. Stdout/stderr дочернего процесса ОБЯЗАТЕЛЬНО
//! piped и вычитываются отдельно от ожидания процесса.
//!
//! Порядок создания движка (зеркалится в [`pick_lang_tag`]):
//! СНАЧАЛА AvailableRecognizerLanguages → сбор тегов; затем кандидаты по
//! предпочтению (auto: ru* → be* → uk* → en* → любой; ru: ru* первыми,
//! затем остальные; en: en* первыми, затем остальные); для каждого
//! кандидата — явное [Windows.Globalization.Language]::new($tag) +
//! TryCreateFromLanguage; null/исключение → HRESULT в stderr-диагностику и
//! СЛЕДУЮЩИЙ кандидат; только если ВСЕ кандидаты не сработали —
//! TryCreateFromUserProfileLanguages (последняя надежда), и лишь затем
//! выход с кодом 3. При наличии движка второй семьи (ru/en) кадр
//! распознаётся дважды, но результаты НЕ склеиваются: каждый движок уходит
//! отдельной секцией и парсится независимо ([`pick_killer`]). Если основной
//! проход дал много мусора (U+FFFD/CJK) — делается доп. проход на
//! альтернативной предобработке и выбирается результат получше.
//!
//! OCR работает ТОЛЬКО через встроенный Windows OCR (WinRT) в оперативной
//! памяти: никаких внешних OCR-утилит, временных файлов и записи на диск.
//! Если Windows OCR недоступен (движок не создан / исключение / таймаут) —
//! возвращается Err с диагностикой, а вызывающий код (монитор смерти) просто
//! пропускает строку «Убийца» и не задерживает уведомление.
//!
//! Карта кодов выхода скрипта (согласована с разбором в [`recognize_text`]):
//! 0 — успех (текст в stdout, итоговая строка `diag engine=yes lang=…`);
//! 1 — необработанное исключение (`diag exception hr=…`). Это код ВЫХОДА,
//!     а НЕ AsyncStatus.Completed: Completed=1 проверяется отдельно для
//!     RecognizeAsync внутри скрипта и успехом процесса НЕ является;
//! 3 — движок не создан ни на одном языке (все кандидаты + профильный
//!     fallback не сработали);
//! 4 — ошибка состояния/ожидания RecognizeAsync (status≠1,
//!     `diag wait-failed` / `diag bad-status`).
//!
//! Изоляция ошибок: при недоступном движке/ошибке/таймауте возвращается Err —
//! вызывающий код (монитор смерти) просто пропускает строку «Убийца» и не
//! задерживает уведомление. При выключенной галочке OCR не вызывается вовсе.

use std::sync::mpsc;
use std::time::Duration;

/// Жёсткий предел на один вызов OCR: дольше — считаем движок зависшим.
const OCR_TIMEOUT: Duration = Duration::from_secs(6);

/// Шаблоны строк чата L2 о смерти (проверка без учёта регистра).
const KILLER_PATTERNS: [&str; 6] = [
    "you have been slain by ",
    "вы погибли от ",
    "вы проиграли персонажу ",
    "slain by ",
    "killed by ",
    "убит ",
];

/// Кодирует кадр в непрерывный 24-бит BMP (BGR, строки снизу вверх,
/// выравнивание 4 px) ПРЯМО В ПАМЯТИ (`Vec<u8>`), без записи на диск.
/// Байты уходят в дочерний PowerShell через stdin → WinRT-декодер читает их
/// из `InMemoryRandomAccessStream`.
pub fn encode_bmp(bgra: &[u8], w: usize, h: usize) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return Err("кадр чата слишком мал для BMP".into());
    }
    let row = w * 3;
    let pad = (4 - row % 4) % 4;
    let mut out: Vec<u8> = Vec::with_capacity(54 + (row + pad) * h);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54u32 + ((row + pad) as u32 * h as u32)).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for x in 0..w {
            let i = (y * w + x) * 4;
            // BMP 24-бит хранит пиксель как B,G,R (не R,G,B!) — порядок каналов
            // в файле обязателен. Вход — BGRA (i= B, i+1= G, i+2= R).
            out.push(bgra[i]); // B
            out.push(bgra[i + 1]); // G
            out.push(bgra[i + 2]); // R
        }
        for _ in 0..pad {
            out.push(0);
        }
    }
    Ok(out)
}

/// Предобработка кадра ПЕРЕД Windows OCR: grayscale (по B,G,R; alpha не
/// учитывается) → авто-инверсия (тёмный фон -> светлый, текст тёмный) →
/// растяжка контраста по перцентилям (p1..медиана) на весь диапазон 0..255.
///
/// Делается в Rust, а не в PowerShell: посимвольный цикл на кропе ~1 млн px
/// в PS 5.1 занимал ~5 с и ловил таймаут 6 с. В Rust тот же объём — единицы
/// миллисекунд.
///
/// Почему перцентили, а не фиксированный порог/бинаризация: замеры показали,
/// что жёсткий порог теряет сглаженные края мелких букв, а фиксированная
/// растяжка вокруг 128 + «аварийный» порог по среднему исходного кадра
/// схлопывали тёмный фон L2-чата в сплошной белый (текст стирался). Здесь
/// гистограмма: медиана — это фон (его в кадре чата большинство), p1 —
/// самые тёмные пиксели текста. Фон (медиана) отображается в 255, текст
/// (p1) — в 0, промежуточные (сглаживание букв) линейно между ними.
///
/// Возвращает [`Prep`] (BGRA, alpha=255, статистика для diag-строки и
/// валидации: доля тёмных пикселей должна быть ≥1%, иначе текст стёрт).
struct Prep {
    pixels: Vec<u8>,
    invert: bool,
    dark_pct: f64,
    nonwhite_pct: f64,
    stats: String,
}

fn preprocess_bgra(bgra: &[u8], w: usize, h: usize) -> Prep {
    preprocess_bgra_mode(bgra, w, h, false)
}

/// Альтернативный вариант предобработки для доп. прохода OCR (когда основной
/// дал много мусора): яркость по каналу max(R,G,B) (цветной текст чата ярче),
/// растяжка по перцентилям p0.5..p95 (вместо p0.1..медиана) — другой контраст
/// без жёсткой бинаризации.
fn preprocess_bgra_alt(bgra: &[u8], w: usize, h: usize) -> Prep {
    preprocess_bgra_mode(bgra, w, h, true)
}

fn preprocess_bgra_mode(bgra: &[u8], w: usize, h: usize, alt: bool) -> Prep {
    let n = w.saturating_mul(h);
    let n = if n == 0 { 1 } else { n };
    let (lo_p, hi_p) = if alt { (0.005, 0.95) } else { (0.001, 0.50) };
    // 1) Grayscale по B,G,R — 4-й байт (alpha=0 в GDI-буфере) НЕ участвует.
    let mut lum = Vec::with_capacity(n);
    let mut hist = [0u32; 256];
    let mut sum0 = 0.0f64;
    let mut min0 = 255u8;
    let mut max0 = 0u8;
    for px in bgra.chunks_exact(4) {
        let l = if alt {
            px[0].max(px[1]).max(px[2]) as f64
        } else {
            0.299 * px[2] as f64 + 0.587 * px[1] as f64 + 0.114 * px[0] as f64
        };
        let v = l.round().clamp(0.0, 255.0) as u8;
        hist[v as usize] += 1;
        sum0 += l;
        if v < min0 {
            min0 = v;
        }
        if v > max0 {
            max0 = v;
        }
        lum.push(v);
    }
    let mean0 = sum0 / n as f64;
    // 2) Медиана = фон (большинство пикселей кадра чата). Тёмный фон
    //    инвертируем ОДИН раз: текст станет тёмным, фон светлым.
    let median = {
        let half = (n as u32) / 2;
        let mut acc = 0u32;
        let mut m = 255u8;
        for (v, &c) in hist.iter().enumerate() {
            acc += c;
            if acc >= half {
                m = v as u8;
                break;
            }
        }
        m
    };
    let invert = median < 128;
    let inv = |v: u8| -> u8 {
        if invert {
            255 - v
        } else {
            v
        }
    };
    // Гистограмма после инверсии.
    let mut hist_inv = [0u32; 256];
    for (v, &c) in hist.iter().enumerate() {
        hist_inv[inv(v as u8) as usize] += c;
    }
    // 3) Перцентили: lo = p1 (текст), hi = медиана (фон) — после инверсии.
    let pct = |p: f64| -> u8 {
        let target = ((n as f64) * p).ceil().max(1.0) as u32;
        let mut acc = 0u32;
        for (v, &c) in hist_inv.iter().enumerate() {
            acc += c;
            if acc >= target {
                return v as u8;
            }
        }
        255
    };
    let lo = pct(lo_p);
    let hi = pct(hi_p);
    // Вырожденный/однотонный кадр: hi==lo — растягивать нечего, всё
    // отображаем в белый (доля тёмных ~0% → валидация вернёт «стёрла текст»).
    let uniform = hi <= lo;
    let scale = if uniform {
        0.0
    } else {
        255.0 / (hi as f64 - lo as f64)
    };
    // 4) Растяжка: фон (hi) -> 255, текст (lo) -> 0, сглаживание линейно.
    let mut out = Vec::with_capacity(n * 4);
    let mut dark = 0usize;
    let mut nonwhite = 0usize;
    let mut sum1 = 0.0f64;
    let mut min1 = 255u8;
    let mut max1 = 0u8;
    for &l in &lum {
        let li = inv(l);
        let v = if uniform {
            255
        } else {
            ((li as f64 - lo as f64) * scale).round().clamp(0.0, 255.0) as u8
        };
        sum1 += v as f64;
        if v < min1 {
            min1 = v;
        }
        if v > max1 {
            max1 = v;
        }
        if v < 128 {
            dark += 1;
        }
        if v < 240 {
            nonwhite += 1;
        }
        out.push(v); // R
        out.push(v); // G
        out.push(v); // B
        out.push(255); // A — всегда 255 (OCR с alpha=0 видит пустоту)
    }
    let mean1 = sum1 / n as f64;
    let dark_pct = 100.0 * dark as f64 / n as f64;
    let nonwhite_pct = 100.0 * nonwhite as f64 / n as f64;
    let prefix = if alt { "alt(max,p0.5..p95): " } else { "" };
    let stats = format!(
        "{prefix}до: min={min0} max={max0} mean={mean0:.0}; после: min={min1} max={max1} mean={mean1:.0}; тёмных(<128)={dark_pct:.1}% не-белых(<240)={nonwhite_pct:.1}% (lo={lo} hi={hi})"
    );
    Prep {
        pixels: out,
        invert,
        dark_pct,
        nonwhite_pct,
        stats,
    }
}

/// Апскейл в 2–3 раза (мелкий шрифт чата L2 иначе не распознаётся) с
/// сохранением пропорций + белое поле (padding 16 px) вокруг. Лимит Windows
/// OCR ~2600 px соблюдается на любом разрешении/DPI.
///
/// Делается в Rust билинейной интерполяцией: результат — ровно тот кадр,
/// который уходит в OCR, и он же показывается мини-превью в UI.
/// Возвращает `(BGRA, proc_w, proc_h, factor)`.
fn upscale_and_pad(px: &[u8], w: usize, h: usize) -> (Vec<u8>, usize, usize, f64) {
    upscale_and_pad_factor(px, w, h, None)
}

/// То же, но с принудительным коэффициентом масштаба (для доп. прохода 2x).
fn upscale_and_pad_factor(
    px: &[u8],
    w: usize,
    h: usize,
    factor_override: Option<f64>,
) -> (Vec<u8>, usize, usize, f64) {
    const PAD: usize = 16;
    let max_content = 2600 - 2 * PAD;
    let mut factor = match factor_override {
        Some(f) => f,
        None => {
            if w < 900 {
                3.0
            } else if w < 1400 {
                2.0
            } else {
                1.0
            }
        }
    };
    if (w as f64) * factor > max_content as f64 {
        factor = (max_content as f64 / w as f64).max(1.0);
    }
    let mut cw = ((w as f64) * factor).round() as usize;
    let mut ch = ((h as f64) * factor).round() as usize;
    if ch > max_content {
        let hs = max_content as f64 / ch as f64;
        cw = ((cw as f64) * hs).round() as usize;
        ch = max_content;
    }
    let cw = cw.max(1);
    let ch = ch.max(1);
    let pw = cw + 2 * PAD;
    let ph = ch + 2 * PAD;
    let mut out = vec![255u8; pw * ph * 4];
    // Билинейный ресемплинг: out(cx,cy) <- px(u,v), u=(cx+0.5)/scale-0.5.
    let sx = w as f64 / cw as f64;
    let sy = h as f64 / ch as f64;
    let gray = |x: usize, y: usize| -> f64 {
        let i = (y * w + x) * 4;
        px[i] as f64
    };
    for cy in 0..ch {
        let fy = ((cy as f64 + 0.5) * sy - 0.5).clamp(0.0, (h - 1) as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(h - 1);
        let wy = fy - y0 as f64;
        for cx in 0..cw {
            let fx = ((cx as f64 + 0.5) * sx - 0.5).clamp(0.0, (w - 1) as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(w - 1);
            let wx = fx - x0 as f64;
            let top = gray(x0, y0) * (1.0 - wx) + gray(x1, y0) * wx;
            let bot = gray(x0, y1) * (1.0 - wx) + gray(x1, y1) * wx;
            let v = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
            let o = ((cy + PAD) * pw + (cx + PAD)) * 4;
            out[o] = v;
            out[o + 1] = v;
            out[o + 2] = v;
            out[o + 3] = 255;
        }
    }
    (out, pw, ph, factor)
}

/// Bootstrap-загрузчик OCR: передаётся в PowerShell через `-EncodedCommand`
/// (base64 UTF-16LE), поэтому .ps1 на диск НЕ пишется. Читает из stdin
/// [4 байта длины скрипта][текст скрипта UTF-8] и запускает его; остаток
/// stdin (BMP кадра) скрипт дочитывает сам. Держим МАЛЕНЬКИМ, чтобы base64
/// гарантированно влез в лимит командной строки Windows (32767 символов).
const OCR_BOOTSTRAP: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$in = [Console]::OpenStandardInput()
function Read-Exact($n) {
    $b = New-Object byte[] $n
    $o = 0
    while ($o -lt $n) {
        $r = $in.Read($b, $o, $n - $o)
        if ($r -le 0) { throw 'stdin closed early' }
        $o += $r
    }
    return ,$b
}
$lenBuf = Read-Exact 4
$len = [BitConverter]::ToInt32($lenBuf, 0)
$scriptBytes = Read-Exact $len
Invoke-Expression ([Text.Encoding]::UTF8.GetString($scriptBytes))
"#;

/// Base64 из UTF-16LE байтов строки (для `-EncodedCommand`). Реализовано
/// вручную, чтобы не тянуть зависимость; bootstrap маленький — стоимость
/// ничтожна.
fn base64_utf16le(s: &str) -> String {
    const CH: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let utf16: Vec<u8> = s
        .encode_utf16()
        .flat_map(|u| [u as u8, (u >> 8) as u8])
        .collect();
    let mut out = String::with_capacity((utf16.len() / 3 + 1) * 4);
    for chunk in utf16.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(CH[((n >> 18) & 63) as usize] as char);
        out.push(CH[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            CH[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            CH[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

const OCR_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# Вывод в stdout/stderr — сырой UTF-8 (не зависит от кодовой страницы
# консоли и работает без консольного окна у GUI-приложения).
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$errStream = [Console]::OpenStandardError()
function Write-Diag([string]$line) {
    $b = $utf8NoBom.GetBytes($line + "`n")
    $errStream.Write($b, 0, $b.Length)
    $errStream.Flush()
}
# Диагностика окружения: версия PowerShell и апартмент потока (STA/MTA).
# WinRT инициализируется в ЭТОМ дочернем процессе сам (UI-поток приложения
# к нему отношения не имеет); апартмент виден в отчёте теста OCR.
Write-Diag ("diag ps=$($PSVersionTable.PSVersion) apartment=$([System.Threading.Thread]::CurrentThread.ApartmentState)")
try {
    # WinRT-мост AsTask живёт в System.Runtime.WindowsRuntime; в Windows
    # PowerShell 5.1 его нужно загрузить явно, иначе [System.WindowsRuntimeSystemExtensions]
    # не находится (и весь OCR падает с исключением).
    Add-Type -AssemblyName System.Runtime.WindowsRuntime
    # Предобработка (grayscale + авто-инверсия + контраст + апскейл 2-3x +
    # белое поле) ЦЕЛИКОМ выполнена в Rust ([`preprocess_bgra`] +
    # [`upscale_and_pad`]): PowerShell-цикл по пикселям занимал ~5 с и ловил
    # таймаут. Сюда приходит уже готовый к OCR BMP — только декодируем его
    # WinRT-декодером (WIC читает BMP напрямую, System.Drawing не нужен).
    $srcW = __SRCW__
    $srcH = __SRCH__
    $procW = __PROCW__
    $procH = __PROCH__
    Write-Diag ("diag prep invert=__INVERT__ __STATS__ (в Rust)")
    Write-Diag ("diag frame src=${srcW}x${srcH} proc=${procW}x${procH} pad=16 factor=__FACTOR__")
    # Кадр приходит через stdin: bootstrap-загрузчик уже прочитал текст этого
    # скрипта, поэтому остаток потока — это BMP. Читаем его ЦЕЛИКОМ в память
    # (InMemoryRandomAccessStream/MemoryStream), БЕЗ файлов на диске.
    $in = [Console]::OpenStandardInput()
    $ms = New-Object System.IO.MemoryStream
    $buf = New-Object byte[] 65536
    while (($r = $in.Read($buf, 0, $buf.Length)) -gt 0) { $ms.Write($buf, 0, $r) }
    $bytes = $ms.ToArray()
    $null = [Windows.Storage.Streams.InMemoryRandomAccessStream,Windows.Storage.Streams,ContentType=WindowsRuntime]
    $null = [Windows.Storage.Streams.DataWriter,Windows.Storage.Streams,ContentType=WindowsRuntime]
    $null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
    $null = [Windows.Graphics.Imaging.SoftwareBitmap,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
    $null = [Windows.Media.Ocr.OcrEngine,Windows.Media.Ocr,ContentType=WindowsRuntime]
    $null = [Windows.Globalization.Language,Windows.Globalization,ContentType=WindowsRuntime]
    # PS 5.1 не умеет напрямую AsTask для IAsyncOperation<T> — берём generic
    # overload рефлексией и ждём .NET Task (он же даёт честный TaskStatus).
    $asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
        $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
    })[0]
    if ($null -eq $asTaskGeneric) { throw 'AsTask(IAsyncOperation<T>) не найден в System.Runtime.WindowsRuntime' }
    function Await-Op {
        param($op, $type)
        $m = $asTaskGeneric.MakeGenericMethod($type)
        $t = $m.Invoke($null, @($op))
        if (-not $t.Wait(2500)) { throw "timeout ожидания WinRT-операции ($type)" }
        return $t
    }
    function Invoke-OcrPass {
        param($engine, $bytes, $label)
        $stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream
        $dw = New-Object Windows.Storage.Streams.DataWriter $stream.GetOutputStreamAt(0)
        $dw.WriteBytes($bytes)
        [void](Await-Op ($dw.StoreAsync()) ([uint32]))
        # DetachStream() отдаёт OutputStreamOverStream БЕЗ Seek — позицию
        # перематываем на самом InMemoryRandomAccessStream (он остаётся живым).
        $stream.Seek(0) | Out-Null
        $dec = (Await-Op ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])).Result
        $sb = (Await-Op ($dec.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])).Result
        $op = $engine.RecognizeAsync($sb)
        try { $task = Await-Op $op ([Windows.Media.Ocr.OcrResult]) } catch {
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            Write-Diag (("diag wait-failed status=$([int]$op.Status) hr=0x{0:x8} msg=$($ex.Message)" -f $hr))
            exit 4
        }
        # AsyncStatus: 0=Started, 1=Completed (успех), 2=Canceled, 3=Error.
        # Публичное $op.Status в PS 5.1 после ожидания «залипает» в 0, поэтому
        # успех определяем по .NET Task: RanToCompletion = успех; Canceled/Error
        # приходят исключением из Wait (HRESULT — в diag wait-failed выше).
        if ($task.Status.ToString() -ne 'RanToCompletion') {
            Write-Diag ("diag bad-status task=$($task.Status)")
            exit 4
        }
        # Строки OcrResult.Lines идут сверху вниз (хронология чата L2: нижняя
        # строка — последняя). Склеиваем ИХ по порядку через "\n", а не берём
        # OcrResult.Text: так границы строк и порядок гарантированно сохраняются.
        $txtLines = @($task.Result.Lines | ForEach-Object { $_.Text })
        $txtOut = $txtLines -join "`n"
        $sb.Dispose()
        Write-Diag ("diag engine=$label status=1(Completed) lang=$($engine.RecognizerLanguage.LanguageTag) text-len=$($txtOut.Length)")
        return $txtOut
    }
    # 1) Available languages FIRST: collect LanguageTags before any engine
    #    creation; exact tag not required (Russian may be "ru", not "ru-RU").
    #    Diag line for the UI: "diag langs=[ru, en-US]".
    $langs = @()
    try { $langs = @([Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages) } catch { $langs = @() }
    $tags = @($langs | ForEach-Object { $_.LanguageTag } | Where-Object { $_ })
    $tagsStr = $tags -join ', '
    Write-Diag ("diag langs=[$tagsStr]")
    # 2) Candidate order per preference (__LANG__: auto|ru|en), mirrors Rust
    #    pick_lang_tag: auto -> ru*, be*, uk*, en*, then any;
    #    ru -> ru* tags first, then others; en -> en* first, then others.
    $pref = '__LANG__'
    $cands = New-Object System.Collections.Generic.List[string]
    $addTag = {
        param($t)
        if ($t -and -not $cands.Contains($t)) { $cands.Add($t) | Out-Null }
    }
    if ($pref -eq 'ru' -or $pref -eq 'en') {
        foreach ($t in $tags) { if ($t -like "$pref*") { & $addTag $t } }
        foreach ($t in $tags) { if ($t -notlike "$pref*") { & $addTag $t } }
    } else {
        foreach ($p in @('ru','be','uk','en')) {
            foreach ($t in $tags) { if ($t -like "$p*") { & $addTag $t } }
        }
        foreach ($t in $tags) { & $addTag $t }
    }
    # 3) Try EACH candidate explicitly: Language::new(tag) +
    #    TryCreateFromLanguage. null OR exception -> HRESULT to stderr diag,
    #    then the NEXT candidate. Exit codes: 1 = exception (outer catch),
    #    3 = no engine at all, 4 = bad AsyncStatus of RecognizeAsync.
    $engine = $null; $langTag = ''; $pickTag = '-'; $hrOut = 'none'
    foreach ($tag in $cands) {
        try {
            $lang = [Windows.Globalization.Language]::new($tag)
            $eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($lang)
            if ($null -ne $eng) {
                $engine = $eng; $pickTag = $tag
                break
            }
            Write-Diag ("diag try tag=$tag created=no hr=none msg=TryCreateFromLanguage null")
        } catch {
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            $hrOut = '0x{0:x8}' -f $hr
            Write-Diag ("diag try tag=$tag created=no hr=$hrOut msg=$($ex.Message)")
        }
    }
    # 4) ONLY if ALL candidates failed: TryCreateFromUserProfileLanguages as
    #    the last resort (and only then).
    if ($null -eq $engine) {
        try {
            $eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
            if ($null -ne $eng) {
                $engine = $eng
                $pickTag = $eng.RecognizerLanguage.LanguageTag
                Write-Diag ("diag profile-fallback created=yes")
            } else {
                Write-Diag ("diag profile-fallback created=no")
            }
        } catch {
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            $hrOut = '0x{0:x8}' -f $hr
            Write-Diag ("diag profile-fallback created=no hr=$hrOut msg=$($ex.Message)")
        }
    }
    # 5) Still null -> exit 3 (no engine / no languages).
    if ($null -eq $engine) {
        Write-Diag ("diag pick=- created=no hr=$hrOut")
        Write-Diag ("diag engine=null available=[$tagsStr]")
        exit 3
    }
    Write-Diag ("diag pick=$pickTag created=yes")
    $langTag = $pickTag
    if ($langTag -eq '') { $langTag = $engine.RecognizerLanguage.LanguageTag }
    # First recognition pass.
    $txt = Invoke-OcrPass $engine $bytes 1
    # Mixed text: if an engine for the OTHER script family (ru vs en,
    # LanguageTag different from the first) is available, recognize the
    # same frame with the second engine and merge the results.
    $engine2 = $null; $lang2Tag = ''; $txt2 = ''
    $fam1 = ''
    if ($langTag -like 'ru*') { $fam1 = 'ru' } elseif ($langTag -like 'en*') { $fam1 = 'en' }
    if ($fam1 -ne '') {
        $fam2 = 'ru'; if ($fam1 -eq 'ru') { $fam2 = 'en' }
        $pick2 = $null
        try {
            $langs2 = @([Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages)
            foreach ($l in $langs2) {
                if ($l.LanguageTag -like "$fam2*" -and $l.LanguageTag -ne $langTag) { $pick2 = $l; break }
            }
        } catch { $pick2 = $null }
        if ($null -ne $pick2) {
            try { $engine2 = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($pick2) } catch { $engine2 = $null }
            if ($null -ne $engine2) { $lang2Tag = $pick2.LanguageTag }
        }
    }
    if ($null -ne $engine2) {
        try {
            $txt2 = Invoke-OcrPass $engine2 $bytes 2
        } catch {
            # Second engine failure must NOT break the first result.
            $txt2 = ''
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            Write-Diag (("diag engine2-failed hr=0x{0:x8} msg=$($ex.Message)" -f $hr))
        }
    }
    # НЕ склеиваем результаты движков в один текст: каждый уходит отдельной
    # секцией @@OCR_BEGIN lang=<tag>@@ ... @@OCR_END@@, Rust разбирает ru и
    # en-US НЕЗАВИСИМО (парсер убийцы сначала пробует один, потом другой).
    $out = New-Object System.Text.StringBuilder
    [void]$out.Append("@@OCR_BEGIN lang=$langTag@@`n")
    [void]$out.Append($txt)
    [void]$out.Append("`n@@OCR_END@@`n")
    if ($null -ne $engine2 -and $lang2Tag -ne '') {
        [void]$out.Append("@@OCR_BEGIN lang=$lang2Tag@@`n")
        [void]$out.Append($txt2)
        [void]$out.Append("`n@@OCR_END@@`n")
    }
    $combined = $out.ToString()
    Write-Diag ("diag text-len=$($combined.Length)")
    # Last diag line: chosen language tag(s) — Rust parses it on success.
    $summary = "diag engine=yes lang=$langTag available=[$tagsStr]"
    if ($lang2Tag -ne '') { $summary += " lang2=$lang2Tag" }
    Write-Diag ($summary)
    $outBytes = $utf8NoBom.GetBytes($combined)
    $stdout = [Console]::OpenStandardOutput()
    $stdout.Write($outBytes, 0, $outBytes.Length)
    $stdout.Flush()
    exit 0
} catch {
    $ex = $_.Exception
    while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
    $hr = 0
    if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
    Write-Diag (("diag exception hr=0x{0:x8} msg=$($ex.Message)" -f $hr))
    exit 1
}
"#;

/// Результат распознавания OCR: текст, теги языка движка и размеры кадра
/// до/после предобработки (для диагностики теста OCR в UI).
pub struct OcrOutcome {
    /// Склеенный текст всех движков (для отображения/совместимости).
    pub text: String,
    /// Результаты ПО ДВИЖКАМ отдельно: `(тег языка, текст)`, напр.
    /// `[("ru", "…"), ("en-US", "…")]`. Парсер убийцы разбирает каждый
    /// движок независимо (ru и en-US НЕ склеиваются в один текст).
    pub engines: Vec<(String, String)>,
    pub langs: String,
    pub frame_src: String,
    pub frame_proc: String,
    /// Кадр, который реально ушёл в OCR (BGRA: grayscale/инверсия/контраст +
    /// апскейл + белое поле) — для мини-превью в «Тест OCR».
    pub preview: (Vec<u8>, usize, usize),
    /// Статистика яркости до/после предобработки и доля тёмных пикселей.
    pub stats: String,
}

/// Результат одного запуска PowerShell-скрипта OCR (одного кадра).
struct OcrPass {
    engines: Vec<(String, String)>,
    langs: String,
    frame_src: String,
    frame_proc: String,
}

/// Разбирает stdout скрипта на секции `@@OCR_BEGIN lang=<tag>@@` …
/// `@@OCR_END@@` — по одной на движок. Возвращает `(тег, текст)` в порядке
/// вывода (первый движок — основной, второй — вторая семья языков).
fn parse_engine_sections(stdout: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur: Option<(String, Vec<String>)> = None;
    let flush = |cur: &mut Option<(String, Vec<String>)>, out: &mut Vec<(String, String)>| {
        if let Some((lg, lines)) = cur.take() {
            out.push((lg, lines.join("\n").trim().to_string()));
        }
    };
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("@@OCR_BEGIN lang=") {
            if let Some(lang) = rest.strip_suffix("@@") {
                flush(&mut cur, &mut out);
                cur = Some((lang.trim().to_string(), Vec::new()));
                continue;
            }
        }
        if line.trim() == "@@OCR_END@@" {
            flush(&mut cur, &mut out);
            continue;
        }
        if let Some((_, lines)) = cur.as_mut() {
            lines.push(line.to_string());
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// Запускает OCR-скрипт на готовом кадре БЕЗ записи на диск: скрипт и BMP
/// уходят в дочерний PowerShell через stdin (bootstrap-загрузчик — через
/// `-EncodedCommand`). Ошибка процесса → Err с диагностикой (HRESULT и т.п.).
fn run_ocr_script(script: &str, bmp: &[u8], lang: &str) -> Result<OcrPass, String> {
    // stdin: [4 байта длины скрипта][скрипт UTF-8][BMP кадра]. Bootstrap
    // дочитает скрипт, а сам скрипт — остаток (BMP) из того же потока.
    let mut payload: Vec<u8> = Vec::with_capacity(4 + script.len() + bmp.len());
    payload.extend_from_slice(&(script.len() as u32).to_le_bytes());
    payload.extend_from_slice(script.as_bytes());
    payload.extend_from_slice(bmp);
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        base64_utf16le(OCR_BOOTSTRAP).as_str(),
    ]);
    run_process_with_stdin(cmd, payload, OCR_TIMEOUT).and_then(|out| {
        if out.status.success() {
            // Пустой текст — НЕ ошибка движка, а просто пустой результат OCR.
            let stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let mut engines = parse_engine_sections(&stdout);
            if engines.is_empty() {
                // Нет секций (старый формат/без разметки) — один движок.
                let raw = stdout.trim().to_string();
                if !raw.is_empty() {
                    let chosen = extract_chosen_langs(stderr.as_bytes());
                    let tag = chosen.split('+').next().unwrap_or("").trim().to_string();
                    let tag = if tag.is_empty() {
                        "OCR".to_string()
                    } else {
                        tag
                    };
                    engines.push((tag, raw));
                }
            }
            let langs = lang_report(&stderr, lang);
            let (frame_src, frame_proc) = extract_frame(&stderr);
            Ok(OcrPass {
                engines,
                langs,
                frame_src,
                frame_proc,
            })
        } else {
            Err(format_ocr_error(
                out.status.code(),
                &String::from_utf8_lossy(&out.stderr),
            ))
        }
    })
}

/// Сколько в тексте движков мусорных символов (U+FFFD, CJK и т.п.) из общего
/// числа не-пробельных. Нужно для решения о доп. проходе OCR.
fn garbage_stats(engines: &[(String, String)]) -> (usize, usize) {
    let mut g = 0usize;
    let mut n = 0usize;
    for (_, t) in engines {
        for c in t.chars() {
            if c.is_whitespace() {
                continue;
            }
            n += 1;
            if is_garbage_char(c) {
                g += 1;
            }
        }
    }
    (g, n)
}

/// Оценка результата прохода OCR для выбора лучшего: (есть ли разобранный
/// убийца, −количество мусора). Больше — лучше.
fn result_score(engines: &[(String, String)]) -> (i32, isize) {
    let has = engines.iter().any(|(_, t)| parse_killer(t).is_some()) as i32;
    let garb = garbage_stats(engines).0 as isize;
    (has, -garb)
}

/// Собирает текст OCR-скрипта с подстановками из Rust (предпочтение языка,
/// статистика предобработки, размеры кадра — для diag-строк). Кадр передаётся
/// через stdin, файлы на диск не пишутся.
fn build_ocr_script(
    prep: &Prep,
    w: usize,
    h: usize,
    proc_w: usize,
    proc_h: usize,
    factor: f64,
    lang: &str,
) -> String {
    OCR_SCRIPT
        .replace("__LANG__", norm_lang_pref(lang))
        .replace("__INVERT__", &prep.invert.to_string())
        .replace("__STATS__", &prep.stats)
        .replace("__SRCW__", &w.to_string())
        .replace("__SRCH__", &h.to_string())
        .replace("__PROCW__", &proc_w.to_string())
        .replace("__PROCH__", &proc_h.to_string())
        .replace("__FACTOR__", &format!("{factor:.2}"))
}

/// Распознаёт текст кадра чата встроенным Windows OCR (с жёстким таймаутом).
/// `lang` — предпочтительный язык («Авто»/«Русский»/«English» либо «auto»/
/// «ru»/«en»): см. [`pick_lang_tag`]. Возвращает [`OcrOutcome`] с текстом по
/// каждому движку отдельно (`engines`); при пустом результате текст — пустая
/// строка (это НЕ ошибка движка).
///
/// ВСЁ В ОПЕРАТИВНОЙ ПАМЯТИ: кадр предобрабатывается и кодируется в BMP в
/// `Vec<u8>`, уходит в дочерний PowerShell через stdin, обратно — текст.
/// Никаких файлов на диске. Если основной проход дал много мусора
/// (U+FFFD/CJK), делается доп. проход на альтернативной предобработке и
/// выбирается результат с меньшим мусором и наличием структуры урона.
///
/// Если Windows OCR недоступен — Err с диагностикой (HRESULT, доступные
/// языки, строки `diag`); вызывающий код просто пропускает строку «Убийца».
pub fn recognize_text(bgra: &[u8], w: usize, h: usize, lang: &str) -> Result<OcrOutcome, String> {
    if w < 8 || h < 8 {
        return Err("область чата слишком мала для OCR".into());
    }
    // Предобработка в Rust (быстро): grayscale + авто-инверсия + контраст,
    // затем апскейл 2-3x и белое поле 16 px. На выходе — ровно тот кадр,
    // который уйдёт в Windows OCR (и он же показывается превью в UI).
    let prep = preprocess_bgra(bgra, w, h);
    // Валидация: если предобработка стёрла текст (не-белых пикселей <1%) —
    // кадр в OCR НЕ отдаём, возвращаем понятную ошибку со статистикой.
    if prep.nonwhite_pct < 1.0 {
        return Err(format!(
            "Предобработка стёрла текст (порог/инверсия): не-белых пикселей {:.2}% (нужно ≥1%). {}",
            prep.nonwhite_pct, prep.stats
        ));
    }
    if prep.dark_pct > 90.0 {
        return Err(format!(
            "Предобработка инвертировала кадр неверно: тёмных пикселей {:.1}% (>90%). {}",
            prep.dark_pct, prep.stats
        ));
    }
    let stats = prep.stats.clone();
    let (frame, proc_w, proc_h, factor) = upscale_and_pad(&prep.pixels, w, h);
    // Кадр → BMP в памяти (без файла) → stdin дочернего процесса.
    let bmp = encode_bmp(&frame, proc_w, proc_h)?;
    let script = build_ocr_script(&prep, w, h, proc_w, proc_h, factor, lang);
    let preview = (frame, proc_w, proc_h);
    let windows_res = run_ocr_script(&script, &bmp, lang);
    // Буфер BMP больше не нужен — освобождаем память сразу после вызова.
    drop(bmp);
    match windows_res {
        Ok(mut best) => {
            let mut best_preview = preview;
            let mut best_stats = stats;
            // Доп. проход: если в тексте много мусора (U+FFFD/CJK ≥5% и ≥6
            // символов) — прогоняем альтернативный кадр (max-канал, p0.5..p95,
            // 2x) и выбираем результат с меньшим мусором и структурой урона.
            let (garb1, nonws1) = garbage_stats(&best.engines);
            if garb1 >= 6 && garb1 * 100 >= nonws1.max(1) * 5 {
                let prep2 = preprocess_bgra_alt(bgra, w, h);
                if prep2.nonwhite_pct >= 1.0 && prep2.dark_pct <= 90.0 {
                    let (frame2, pw2, ph2, f2) =
                        upscale_and_pad_factor(&prep2.pixels, w, h, Some(2.0));
                    if let Ok(bmp2) = encode_bmp(&frame2, pw2, ph2) {
                        let script2 = build_ocr_script(&prep2, w, h, pw2, ph2, f2, lang);
                        let pass2 = run_ocr_script(&script2, &bmp2, lang);
                        drop(bmp2);
                        if let Ok(p2) = pass2 {
                            let s1 = result_score(&best.engines);
                            let s2 = result_score(&p2.engines);
                            eprintln!(
                                "[OCR] доп. проход (alt 2x): мусор {}→{}, оценка {:?}→{:?}",
                                garb1,
                                garbage_stats(&p2.engines).0,
                                s1,
                                s2
                            );
                            if s2 > s1 {
                                best = p2;
                                best_preview = (frame2, pw2, ph2);
                                best_stats = prep2.stats.clone();
                            }
                        }
                    }
                }
            }
            let text = best
                .engines
                .iter()
                .map(|(_, t)| t.clone())
                .collect::<Vec<_>>()
                .join("\n");
            Ok(OcrOutcome {
                text,
                engines: best.engines,
                langs: best.langs,
                frame_src: best.frame_src,
                frame_proc: best.frame_proc,
                preview: best_preview,
                stats: best_stats,
            })
        }
        // Windows OCR недоступен — возвращаем ошибку как есть. Монитор
        // смерти просто пропустит строку «Убийца», не задерживая уведомление.
        Err(win_err) => Err(win_err),
    }
}

/// Запускает процесс с piped stdin/stdout/stderr: stdin-буфер пишется в
/// отдельном потоке, stdout/stderr вычитываются параллельными потоками.
fn run_process_with_stdin(
    mut cmd: std::process::Command,
    stdin_payload: Vec<u8>,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW — окно не мигает
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("запуск процесса OCR: {e}"))?;
    let deadline = std::time::Instant::now() + timeout;

    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "stdout-поток OCR недоступен".to_string())?;
    let mut child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| "stderr-поток OCR недоступен".to_string())?;
    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "stdin-поток OCR недоступен".to_string())?;
    // Пишем stdin в отдельном потоке: основной поток тем временем вычитывает
    // stdout/stderr (иначе дедлок на большом BMP). drop закрывает stdin →
    // дочерний процесс видит EOF и дочитывает кадр.
    std::thread::spawn(move || {
        use std::io::Write;
        let _ = child_stdin.write_all(&stdin_payload);
    });

    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = Vec::new();
        let result = child_stdout
            .read_to_end(&mut bytes)
            .map(|_| bytes)
            .map_err(|e| format!("чтение stdout процесса OCR: {e}"));
        let _ = stdout_tx.send(result);
    });
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = Vec::new();
        let result = child_stderr
            .read_to_end(&mut bytes)
            .map(|_| bytes)
            .map_err(|e| format!("чтение stderr процесса OCR: {e}"));
        let _ = stderr_tx.send(result);
    });

    let collect_output = || {
        let stdout = stdout_rx.recv();
        let stderr = stderr_rx.recv();
        let stdout_joined = stdout_reader.join();
        let stderr_joined = stderr_reader.join();
        match (stdout, stderr, stdout_joined, stderr_joined) {
            (Ok(Ok(stdout)), Ok(Ok(stderr)), Ok(()), Ok(())) => Ok((stdout, stderr)),
            (Err(_), _, _, _) => Err("канал stdout процесса OCR закрыт".to_string()),
            (_, Err(_), _, _) => Err("канал stderr процесса OCR закрыт".to_string()),
            (Ok(Err(e)), _, _, _) => Err(e),
            (_, Ok(Err(e)), _, _) => Err(e),
            (_, _, Err(_), _) => {
                Err("поток чтения stdout процесса OCR завершился с ошибкой".into())
            }
            (_, _, _, Err(_)) => {
                Err("поток чтения stderr процесса OCR завершился с ошибкой".into())
            }
        }
    };

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = collect_output();
                return Err("OCR timeout: процесс остановлен".into());
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = collect_output();
                return Err(format!("ожидание процесса OCR: {e}"));
            }
        }
    };
    let (stdout, stderr) = collect_output()?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Доступные языки OCR из диагностики скрипта: строка `diag langs=[...]`.
fn extract_available_langs(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("diag langs=[") {
            if let Some(end) = rest.find(']') {
                let inner = rest[..end].trim();
                if !inner.is_empty() {
                    return Some(inner.to_string());
                }
            }
        }
    }
    None
}

/// Доступные языки OCR из текста ошибки (для строки «Язык: …» в UI).
pub fn available_langs_from_error(err: &str) -> String {
    for marker in ["Доступные языки OCR: [", "доступные языки OCR: ["] {
        if let Some(pos) = err.find(marker) {
            let rest = &err[pos + marker.len()..];
            if let Some(end) = rest.find(']') {
                return rest[..end].to_string();
            }
        }
    }
    String::new()
}

/// HRESULT из диагностики скрипта (первое `hr=0x…`).
fn extract_hr(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if let Some(pos) = line.find("hr=0x") {
            let rest = &line[pos + 3..];
            let hr: String = rest
                .chars()
                .take_while(|c| c.is_ascii_hexdigit() || *c == 'x')
                .collect();
            if hr.len() > 2 {
                return Some(hr);
            }
        }
    }
    None
}

/// Понятное сообщение об ошибке Windows OCR по stderr скрипта: при
/// не созданном движке — с HRESULT, списком доступных языков и подсказкой
/// про администратора/регистрацию Windows.Media.Ocr.
fn format_ocr_error(code: Option<i32>, stderr: &str) -> String {
    let diag_flat = stderr.trim().replace('\n', " | ");
    let avail = extract_available_langs(stderr);
    let no_engine = code == Some(3) || stderr.contains("diag engine=null");
    if no_engine {
        let mut s = String::from("Не удалось создать OCR-движок ни для одного языка");
        if let Some(hr) = extract_hr(stderr) {
            s.push_str(&format!(" (HRESULT: {hr})"));
        }
        if let Some(a) = &avail {
            s.push_str(&format!(". Доступные языки OCR: [{a}]"));
        }
        s.push_str(
            ". Windows OCR недоступен в этом приложении. Попробуйте запустить от имени администратора или проверьте регистрацию компонента Windows.Media.Ocr.",
        );
        if !diag_flat.is_empty() {
            s.push_str(&format!(" Диагностика: {diag_flat}"));
        }
        return s;
    }
    let mut s = format!("OCR-движок недоступен или ошибка (код {:?})", code);
    if let Some(a) = &avail {
        s.push_str(&format!("; доступные языки OCR: [{a}]"));
    }
    if !diag_flat.is_empty() {
        s.push_str(&format!(": {diag_flat}"));
    }
    s
}

/// Извлекает выбранные теги языков из stderr скрипта: последняя строка
/// `diag engine=yes lang=X [lang2=Y]` (пустые значения отбрасываются).
fn extract_chosen_langs(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut tail: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("diag engine=yes ") {
            tail = Some(rest.to_string());
        }
    }
    let Some(tail) = tail else {
        return String::new();
    };
    let mut out: Vec<String> = Vec::new();
    for tok in tail.split_whitespace() {
        let value = if let Some(v) = tok.strip_prefix("lang2=") {
            v
        } else if let Some(v) = tok.strip_prefix("lang=") {
            v
        } else {
            continue;
        };
        if !value.is_empty() {
            out.push(value.to_string());
        }
    }
    out.join(" + ")
}

/// Строка «Язык: …» для UI: выбранные теги движка + явное предупреждение,
/// если движок для запрошенного языка не создался (использован другой тег).
/// Фолбэк-источник тега — `diag pick=<tag> created=yes`, если итоговая
/// `diag engine=yes …` по какой-то причине не попала в stderr.
fn lang_report(stderr: &str, pref: &str) -> String {
    let mut chosen = extract_chosen_langs(stderr.as_bytes());
    if chosen.is_empty() {
        for line in stderr.lines() {
            if let Some(rest) = line.trim().strip_prefix("diag pick=") {
                if let Some(tag) = rest.split_whitespace().next() {
                    if tag != "-" {
                        chosen = tag.to_string();
                    }
                    break;
                }
            }
        }
    }
    let fam = norm_lang_pref(pref);
    if fam != "auto" && !chosen.is_empty() {
        let first = chosen.split('+').next().unwrap_or("").trim().to_string();
        if !first.is_empty() && !tag_starts_with(&first, fam) {
            return format!(
                "{chosen} (движок для «{}» не создан, использован: {first})",
                pref
            );
        }
    }
    chosen
}

/// Размеры кадра до/после предобработки из строки
/// `diag frame src=WxH proc=WxH pad=… factor=…` (пустые строки, если нет).
fn extract_frame(stderr: &str) -> (String, String) {
    for line in stderr.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("diag frame src=") {
            let mut it = rest.split_whitespace();
            let src = it.next().unwrap_or("").to_string();
            let proc = it
                .find_map(|t| t.strip_prefix("proc="))
                .unwrap_or("")
                .to_string();
            return (src, proc);
        }
    }
    (String::new(), String::new())
}

/// Нормализует предпочтительный язык к семейству: «ru»/«Русский» → `ru`,
/// «en»/«English» → `en`; всё остальное (включая «Авто»/«auto»/пустое) → `auto`.
fn norm_lang_pref(pref: &str) -> &'static str {
    match pref.trim().to_lowercase().as_str() {
        "ru" | "rus" | "русский" => "ru",
        "en" | "eng" | "english" => "en",
        _ => "auto",
    }
}

/// Тег начинается с заданного ASCII-префикса без учёта регистра
/// («ru-RU», «ru», «RU» — все подходят под `ru`).
fn tag_starts_with(tag: &str, prefix: &str) -> bool {
    tag.len() >= prefix.len() && tag[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Выбор тега языка OCR по предпочтению (зеркало логики скрипта):
/// - `ru` → первый тег на `ru*`;
/// - `en` → первый тег на `en*`;
/// - `auto` (и любое неизвестное значение) → первый `ru*`, затем `be*`,
///   затем `uk*`, затем `en*`, затем первый доступный тег;
/// - точного совказания тега не требуется (в системе тег может быть «ru»,
///   а не «ru-RU»); пустой список тегов → `None`.
pub fn pick_lang_tag(tags: &[String], pref: &str) -> Option<String> {
    let tags: Vec<&str> = tags
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if tags.is_empty() {
        return None;
    }
    let first_of = |prefix: &str| {
        tags.iter()
            .find(|t| tag_starts_with(t, prefix))
            .map(|t| t.to_string())
    };
    match norm_lang_pref(pref) {
        "ru" => first_of("ru"),
        "en" => first_of("en"),
        _ => {
            for prefix in ["ru", "be", "uk", "en"] {
                if let Some(t) = first_of(prefix) {
                    return Some(t);
                }
            }
            tags.first().map(|t| t.to_string())
        }
    }
}

/// Служебные слова строки урона и их OCR-искажения (после [`fold_word`]):
/// «получает от цели», «ед», «ea», «ed», «урона»/«YPHA» и т.п.
const SERVICE_WORDS: &[&str] = &[
    "получает",
    "получают",
    "наносит",
    "наносят",
    "от",
    "цели",
    "цель",
    "урон",
    "урона",
    "урону",
    "ед",
    "еа",
    "еd",
    "дамаг",
    "dамage",
];

/// Символ — OCR-мусор (U+FFFD, CJK-иероглифы, кана/хангыль, полноширинные
/// формы, управляющие символы). Такие символы чистятся из текста перед
/// разбором и считаются при выборе лучшего прохода OCR.
fn is_garbage_char(c: char) -> bool {
    if c == '\u{FFFD}' {
        return true;
    }
    let u = c as u32;
    matches!(
        u,
        0x2E80..=0x2FFF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3100..=0x312F
            | 0x31A0..=0x31BF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    ) || (c.is_control() && !c.is_whitespace())
}

/// Количество мусорных символов в тексте (для доп. прохода OCR).
pub fn garbage_count(text: &str) -> usize {
    text.chars().filter(|&c| is_garbage_char(c)).count()
}

/// Чистка OCR-текста: удаляет `\uFFFD`, CJK-иероглифы и прочий мусор,
/// оставляя кириллицу, латиницу, цифры, знаки препинания и пробелы.
pub fn clean_ocr_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let keep = c.is_whitespace()
            || c.is_ascii_alphanumeric()
            || c.is_ascii_punctuation()
            || ('\u{0400}'..='\u{04FF}').contains(&c)
            || matches!(c, '«' | '»' | '—' | '–' | '…' | '№' | '±');
        if keep {
            out.push(c);
        }
    }
    out
}

/// Homoglyph fold: похожие латинские буквы → кириллические (нижний регистр).
/// Используется ТОЛЬКО для сравнения служебных слов/фразы, не для вывода
/// ника (ник возвращается в исходном написании).
fn fold_char(c: char) -> char {
    let lc = c.to_lowercase().next().unwrap_or(c);
    match lc {
        'a' => 'а',
        'b' => 'в',
        'c' => 'с',
        'e' => 'е',
        'h' => 'н',
        'k' => 'к',
        'm' => 'м',
        'o' => 'о',
        'p' => 'р',
        't' => 'т',
        'u' => 'и',
        'v' => 'и',
        'x' => 'х',
        'y' => 'у',
        'n' => 'п',
        'q' => 'ц',
        'r' => 'г',
        other => other,
    }
}

fn fold_word(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .map(fold_char)
        .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Нечёткое сравнение для фразы: точное или расстояние ≤2 для слов от 4
/// букв, ≤1 для 3 букв. Покрывает «nonyqaeT»→«получает», «OT»→«от»,
/// «qenTv»→«цели».
fn word_close(folded: &str, target: &str) -> bool {
    if folded == target {
        return true;
    }
    let lb = target.chars().count();
    let max_d = if lb >= 4 {
        2
    } else if lb == 3 {
        1
    } else {
        0
    };
    if max_d == 0 {
        return false;
    }
    if folded.chars().count().abs_diff(lb) > max_d {
        return false;
    }
    edit_distance(folded, target) <= max_d
}

/// Строгое сравнение для служебных слов: точное или расстояние ≤1 только для
/// слов от 5 букв (чтобы не отбрасывать короткие ники).
fn word_close_strict(folded: &str, target: &str) -> bool {
    if folded == target {
        return true;
    }
    let lb = target.chars().count();
    if lb < 5 {
        return false;
    }
    if folded.chars().count().abs_diff(lb) > 1 {
        return false;
    }
    edit_distance(folded, target) <= 1
}

/// Снимает обрамляющую пунктуацию с токена (скобки-«[CLAN]» и дефис числа
/// урона сохраняются).
fn strip_token_punct(s: &str) -> &str {
    s.trim_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '«' | '»' | '(' | ')' | '…' | '`'
        )
    })
}

/// Крупное число урона вида `\d[\d,]{2,}` с необязательным знаком «-»/«+»
/// (например `1,354,945`, `-50,000`, `375`).
fn is_damage_number(core: &str) -> bool {
    let t = core.trim_start_matches(['-', '+']);
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_digit() {
        return false;
    }
    let mut digits = 1usize;
    let mut total = 1usize;
    for c in chars {
        if c.is_ascii_digit() {
            digits += 1;
            total += 1;
        } else if c == ',' {
            total += 1;
        } else {
            return false;
        }
    }
    total >= 3 && digits >= 2
}

/// Токен — просто число (возможно с разделителями/процентами): например
/// «375» в начале строки урона — это НЕ ник.
fn is_number_token(core: &str) -> bool {
    let t = core.trim_start_matches(['-', '+']);
    !t.is_empty()
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '%'))
}

/// Маркер урона после числа: «ед», «ea», «ed», «урона», «YPHA» (fold →
/// «урна», расстояние 1 от «урона») и т.п.
fn is_damage_marker(tok: &str) -> bool {
    let core = strip_token_punct(tok);
    if core.is_empty() {
        return false;
    }
    let f = fold_word(core);
    if matches!(
        f.as_str(),
        "ед" | "еа" | "еd" | "урон" | "урона" | "урону" | "дамаг" | "dамage"
    ) {
        return true;
    }
    word_close_strict(&f, "урона")
}

/// Служебное слово/OCR-искажение служебного слова строки урона.
fn is_service_word(core: &str) -> bool {
    let f = fold_word(core);
    if f.is_empty() {
        return true;
    }
    if SERVICE_WORDS
        .iter()
        .any(|w| f == *w || word_close_strict(&f, w))
    {
        return true;
    }
    // Латинские OCR-искажения «цели»/«получает» («qenTv», «nonyqaeT»).
    let has_latin = core.chars().any(|c| c.is_ascii_alphabetic());
    if has_latin && (word_close(&f, "цели") || word_close(&f, "получает")) {
        return true;
    }
    false
}

/// Одна строка урона чата L2 в хронологическом порядке (сверху вниз):
/// «<Victim> получает от цели <Attacker> <число> ед. урона».
#[derive(Debug, Clone, PartialEq, Eq)]
struct DamageLine {
    victim: Option<String>,
    attacker: String,
}

/// Все строки урона вида «<Victim> получает от цели <Attacker> …» в порядке
/// строк OCR (сверху вниз) с homoglyph fold и нечётким сравнением служебной
/// фразы (покрывает «nonyqaeT OT qenTv»). Ники возвращаются в исходном
/// написании.
fn parse_damage_lines(text: &str) -> Vec<DamageLine> {
    const PHRASE: [&str; 3] = ["получает", "от", "цели"];
    let mut out = Vec::new();
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 4 {
            continue;
        }
        for i in 0..=toks.len() - 3 {
            let f0 = fold_word(toks[i]);
            let f1 = fold_word(toks[i + 1]);
            let f2 = fold_word(toks[i + 2]);
            if !(word_close(&f0, PHRASE[0])
                && word_close(&f1, PHRASE[1])
                && word_close(&f2, PHRASE[2]))
            {
                continue;
            }
            // Жертва — ближайший осмысленный токен перед «получает».
            let victim = toks[..i].iter().rev().find_map(|tok| {
                let core = strip_token_punct(tok);
                if core.is_empty()
                    || is_number_token(core)
                    || is_damage_number(core)
                    || is_service_word(core)
                    || !core.chars().any(|c| c.is_alphabetic())
                {
                    return None;
                }
                let name = clean_name(core);
                (name.chars().count() >= 2).then_some(name)
            });
            // Атакующий — первый ник после «от цели» до числа урона.
            let mut attacker: Option<String> = None;
            for tok in toks.iter().skip(i + 3) {
                let core = strip_token_punct(tok);
                if core.is_empty() {
                    continue;
                }
                if is_damage_number(core) || is_number_token(core) {
                    break;
                }
                if is_service_word(core) || is_damage_marker(core) {
                    continue;
                }
                if let Some(name) = first_token_name(core) {
                    attacker = Some(name);
                }
                break;
            }
            if let Some(attacker) = attacker {
                out.push(DamageLine { victim, attacker });
            }
            break;
        }
    }
    out
}

/// Ключ сравнения ников: без регистра/пунктуации/подчёркиваний, с homoglyph
/// fold (латинские двойники → кириллица), чтобы один и тот же ник в строках
/// урона и плашке считался одним именем даже при OCR-разнобое регистра.
fn name_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .map(fold_char)
        .collect()
}

fn names_equal(a: &str, b: &str) -> bool {
    let ka = name_key(a);
    !ka.is_empty() && ka == name_key(b)
}

/// Выбирает убийцу по строкам урона (сверху вниз, последняя = нижняя).
///
/// 1. Последний удар в чате — нижняя строка урона; её жертва и есть игрок
///    (если нижняя строка — самоурон, жертва всё равно игрок). Идём СНИЗУ
///    ВВЕРХ до ближайшей строки, где жертва — игрок, а атакующий — другой ник
///    (self-damage пропускаем). Ник убийцы берётся из низа после «от цели».
/// 2. Если строк с распознанной жертвой нет (шум/числа) — атакующий нижней
///    строки урона.
/// 3. `hint` (плашка «Вы проиграли персонажу X» / «Вы погибли от X») —
///    подтверждение и последний резерв, если по строкам урона убийца не найден.
fn killer_from_damage_lines(lines: &[DamageLine], hint: Option<&str>) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    // Жертва самой нижней строки урона — мёртвый игрок (хронология чата L2:
    // сверху вниз; последняя строка — последний удар по игроку).
    let player_key = lines.iter().rev().find_map(|l| {
        l.victim
            .as_ref()
            .map(|v| name_key(v))
            .filter(|k| !k.is_empty())
    });
    if let Some(pk) = player_key {
        for l in lines.iter().rev() {
            let Some(v) = &l.victim else { continue };
            if name_key(v) != pk {
                continue; // жертва — враг, игнорируем (игрок сам бил врага)
            }
            if names_equal(v, &l.attacker) {
                continue; // self-damage/отражение — идём выше
            }
            return Some(l.attacker.clone());
        }
        // У игрока только self-damage — убийца по строкам не определён.
        return hint.map(str::to_string);
    }
    // Жертвы не распознаны (числа/шум) — атакующий нижней строки урона.
    lines
        .iter()
        .rev()
        .find_map(|l| l.victim.is_none().then(|| l.attacker.clone()))
        .or_else(|| hint.map(str::to_string))
}

/// Строки смерти L2 («You have been slain by …», «Вы погибли от …» и т.п.).
fn parse_kill_patterns(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    for pat in KILLER_PATTERNS {
        if let Some(pos) = lower.find(pat) {
            let rest = text.get(pos + pat.len()..)?;
            let line = rest.lines().next().unwrap_or("");
            // Плашка «Вы проиграли персонажу X и теряете N ед. жизни!»:
            // имя убийцы — до « и теряете».
            let line = line.split(" и теряете").next().unwrap_or(line);
            let name = clean_name(line);
            if name.chars().count() >= 2 {
                return Some(name);
            }
        }
    }
    None
}

/// СТРУКТУРНЫЙ FALLBACK: если фраза не распозналась точно — ищем строку боя
/// по структуре: крупное число урона (`\d[\d,]{2,}`) + маркер урона рядом
/// («ед»/«ea»/«ed»/«урона»/«YPHA») ИЛИ число с разделителем тысяч/≥5 цифр;
/// ник — ближайший токен перед числом, не являющийся служебным словом,
/// числом или пунктуацией. Работает для любого имени (кириллица/латиница/
/// цифры/скобки).
fn parse_damage_structural(text: &str) -> Option<String> {
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        for (i, tok) in toks.iter().enumerate() {
            let core = strip_token_punct(tok);
            if !is_damage_number(core) {
                continue;
            }
            let t = core.trim_start_matches(['-', '+']);
            let has_marker = toks.iter().skip(i + 1).take(3).any(|m| is_damage_marker(m));
            let large = t.contains(',') || t.chars().filter(|c| c.is_ascii_digit()).count() >= 5;
            if !has_marker && !large {
                continue;
            }
            for back in toks[..i].iter().rev() {
                let c = strip_token_punct(back);
                if c.is_empty() {
                    continue;
                }
                if is_service_word(c) {
                    continue;
                }
                if is_number_token(c) || is_damage_number(c) {
                    continue;
                }
                if !c.chars().any(|ch| ch.is_alphabetic()) {
                    continue;
                }
                let name = clean_name(c);
                if name.chars().count() >= 2 {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Имя убийцы из распознанного текста ОДНОГО движка (None — не найден).
/// Порядок: очистка мусора → строки урона «<Victim> получает от цели
/// <Attacker> …» (берётся нижняя строка, где жертва — игрок, а атакующий —
/// другой ник; плашка/строка смерти служит подтверждением) → строки смерти
/// («slain by»/«погибли от»/«проиграли персонажу») → структурный fallback по
/// числу урона. Строки урона, если они распознаны, приоритетнее и не
/// подменяются structural-разбором (self-damage не должен стать «убийцей»).
pub fn parse_killer(text: &str) -> Option<String> {
    let cleaned = clean_ocr_text(text);
    let hinted = parse_kill_patterns(&cleaned);
    let damage_lines = parse_damage_lines(&cleaned);
    if !damage_lines.is_empty() {
        return killer_from_damage_lines(&damage_lines, hinted.as_deref()).or(hinted);
    }
    if let Some(name) = hinted {
        return Some(name);
    }
    parse_damage_structural(&cleaned)
}

/// Разбор результатов ДВИЖКОВ ПООТДЕЛЬНОСТИ (ru и en-US не склеиваются):
/// каждый текст чистится и парсится независимо; среди найденных кандидатов
/// выбирается лучший — с меньшим количеством мусора, при равенстве — более
/// ранний движок (основной, обычно ru). Возвращает `(тег языка, ник)`.
pub fn pick_killer(engines: &[(String, String)]) -> Option<(String, String)> {
    let mut best: Option<(usize, usize, String, String)> = None;
    for (idx, (lang, text)) in engines.iter().enumerate() {
        let Some(name) = parse_killer(text) else {
            continue;
        };
        let garb = garbage_count(text);
        let better = match &best {
            None => true,
            Some((bg, bidx, _, _)) => (garb, idx) < (*bg, *bidx),
        };
        if better {
            best = Some((garb, idx, lang.clone(), name));
        }
    }
    best.map(|(_, _, lang, name)| (lang, name))
}

/// Ник — первый токен после шаблона урона (до числа урона). Обязан содержать
/// букву (кириллица/латиница), иначе это число урона, а не ник. Скобки/дефисы
/// в нике сохраняются (чистка хвостовой пунктуации — в [`clean_name`]).
fn first_token_name(rest: &str) -> Option<String> {
    let token = rest.split_whitespace().next()?;
    if !token.chars().any(|c| c.is_alphabetic()) {
        return None;
    }
    let cleaned = clean_name(token);
    if cleaned.chars().count() >= 2 {
        Some(cleaned)
    } else {
        None
    }
}

fn clean_name(s: &str) -> String {
    // Хвостовые теги чата L2 вида «<7>» отрезаем до имени.
    let t = s.split('<').next().unwrap_or(s).trim();
    let t = t.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ':' | ';' | '"' | '\'' | ')' | ']' | '>' | '-'
        )
    });
    let t = t.trim();
    let joined = t.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(64).collect()
}

/// Убийца для события смерти: при выключенной галочке OCR НЕ вызывается
/// (ни скриншота, ни процесса, ни CPU). Возвращает `(имя, причина)`:
/// `Some(name)` — имя убийцы; `None` в первой позиции — не найдено, во
/// второй — причина (текст ошибки OCR или «шаблон не найден»), которую
/// вызывающий код логирует один раз на событие.
pub fn detect_killer(
    enabled: bool,
    bgra: &[u8],
    w: usize,
    h: usize,
    lang_pref: &str,
) -> (Option<String>, Option<String>) {
    if !enabled {
        return (None, None);
    }
    match recognize_text(bgra, w, h, lang_pref) {
        Ok(outcome) => {
            if outcome.engines.iter().all(|(_, t)| t.trim().is_empty())
                && outcome.text.trim().is_empty()
            {
                return (
                    None,
                    Some("OCR вернул пустой результат (пустой текст — не ошибка движка)".into()),
                );
            }
            let picked = if outcome.engines.is_empty() {
                parse_killer(&outcome.text).map(|n| (String::new(), n))
            } else {
                pick_killer(&outcome.engines)
            };
            match picked {
                Some((_, name)) => (Some(name), None),
                None => {
                    let total: usize = if outcome.engines.is_empty() {
                        outcome.text.chars().count()
                    } else {
                        outcome.engines.iter().map(|(_, t)| t.chars().count()).sum()
                    };
                    (
                        None,
                        Some(format!(
                            "шаблон убийцы не найден в распознанном тексте ({total} символов)"
                        )),
                    )
                }
            }
        }
        Err(e) => (None, Some(format!("ошибка OCR: {e}"))),
    }
}

/// Окно «Воскрешение» узнаётся по его надписям: заголовок «Воскрешение» или
/// кнопка «В ближайший город». Это подтверждение НАСТОЯЩЕЙ смерти: при баге /
/// телепорте / ресинке (персонаж жив, а HP в HUD обнулилось) окна воскрешения
/// нет, поэтому такую «смерть» не подтверждаем и ложное уведомление не шлём.
/// Проверка нечувствительна к регистру и распознаёт русские и английские
/// варианты надписей окна.
pub fn resurrection_text_found(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("воскрешен")
        || lower.contains("возрожден")
        || lower.contains("воскреснуть")
        || lower.contains("resurrect")
        || lower.contains("restart")
        || lower.contains("nearest town")
        || lower.contains("to town")
        || lower.contains("ближайший город")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_killer_finds_name_in_all_patterns() {
        assert_eq!(
            parse_killer("You have been slain by DragonRider.").as_deref(),
            Some("DragonRider")
        );
        assert_eq!(
            parse_killer("Сообщение чата\nВы погибли от Барон Сир. <7>\nследующая строка")
                .as_deref(),
            Some("Барон Сир")
        );
        assert_eq!(
            parse_killer("orc killed by Ghost Archer").as_deref(),
            Some("Ghost Archer")
        );
        assert_eq!(
            parse_killer("НЕВЗЯТЫЙ убит сервером").as_deref(),
            Some("сервером")
        );
        assert_eq!(
            parse_killer("you slain by DarkElven ").as_deref(),
            Some("DarkElven")
        );
    }

    #[test]
    fn parse_killer_returns_none_without_pattern() {
        assert_eq!(parse_killer(""), None);
        assert_eq!(parse_killer("просто текст чата без шаблонов"), None);
        assert_eq!(parse_killer("slain by"), None);
    }

    #[test]
    fn resurrection_text_found_matches_dialog_labels() {
        // Заголовок + кнопка окна «Воскрешение» — настоящая смерть подтверждена.
        assert!(resurrection_text_found("Воскрешение\nВ ближайший город"));
        assert!(resurrection_text_found("воскрешение"));
        assert!(resurrection_text_found("В БЛИЖАЙШИЙ ГОРОД"));
        assert!(resurrection_text_found("Персонаж возрожден"));
        assert!(resurrection_text_found("Нажмите, чтобы ВОСКРЕСНУТЬ"));
        assert!(resurrection_text_found("Resurrect"));
        assert!(resurrection_text_found("RESTART"));
        assert!(resurrection_text_found("Nearest Town"));
        assert!(resurrection_text_found("Return to TOWN"));
        // Обычный чат/строки урона — окна воскрешения нет.
        assert!(!resurrection_text_found(
            "gavgrav_27 получает от цели объект279_45 3,296,687 ед. урона."
        ));
        assert!(!resurrection_text_found(
            "You have been slain by DragonRider."
        ));
        assert!(!resurrection_text_found(""));
    }

    #[test]
    fn parse_killer_damage_line_extracts_nick() {
        // Строка урона WITHOUT минуса перед числом — ник всё равно извлекается.
        assert_eq!(
            parse_killer("375 получает от цели Tippi 1,354,945 ед. урона.").as_deref(),
            Some("Tippi")
        );
        // С минусом перед числом — тот же ник.
        assert_eq!(
            parse_killer("375 получает от цели Tippi -1,354,945 ед. урона.").as_deref(),
            Some("Tippi")
        );
        // Ник со скобками/латиницей сохраняется.
        assert_eq!(
            parse_killer("[CLAN]Dark получает от цели byAmios 500 ед. урона.").as_deref(),
            Some("byAmios")
        );
        // Кириллический ник.
        assert_eq!(
            parse_killer("игрок получает от цели Тёмный рыцарь 9,000 ед. урона.").as_deref(),
            Some("Тёмный")
        );
        // Если после шаблона только число (никогда) — не ник.
        assert_eq!(
            parse_killer("375 получает от цели 1,354,945 ед. урона."),
            None
        );
    }

    #[test]
    fn parse_killer_uses_bottom_damage_line_against_player() {
        // Хронология чата L2: строки сверху вниз, нижняя — последний удар.
        // Сначала игрок gavgrav_27 бил врага (жертва — враг), затем погиб от
        // него. Убийца — атакующий НИЖНЕЙ строки, а не сам игрок.
        let chat = "PaaRizTpaBmaя_45 получает от цели gavgrav_27 50000 ед. урона.\n\
                    gavgrav_27 получает от цели PaaRizTpaBmaя_45 1,480,960 ед. урона.\n\
                    gavgrav_27 получает от цели PaaRizTpaBmaя_45 -2,147,483,648 ед. урона.";
        assert_eq!(parse_killer(chat).as_deref(), Some("PaaRizTpaBmaя_45"));
        assert_ne!(parse_killer(chat).as_deref(), Some("gavgrav_27"));
        // Плашка «Вы проиграли персонажу …» подтверждает того же убийцу.
        let with_banner =
            format!("Вы проиграли персонажу PaaRizTpaBmaя_45 и теряете 1 ед. жизни!\n{chat}");
        assert_eq!(
            parse_killer(&with_banner).as_deref(),
            Some("PaaRizTpaBmaя_45")
        );
        // OCR-искажения служебной фразы («nonyqaeT OT qenTv»): порядок строк
        // и выбор нижней строки сохраняются.
        let ocr = "PaaRizTpaBmaя_45 nonyqaeT OT qenTv gavgrav_27 50,000 ea. YPHA.\n\
                   gavgrav_27 nonyqaeT OT qenTv PaaRizTpaBmaя_45 -2,147,483,648 ea. YPHA.";
        assert_eq!(parse_killer(ocr).as_deref(), Some("PaaRizTpaBmaя_45"));
    }

    #[test]
    fn parse_killer_accepts_object_nick_as_player_killer() {
        // «объект279_45» — ник игрока на этом сервере, а не суммон: никакого
        // фильтра по шаблону «объект\d+_\d+» нет, ник выводится как есть.
        assert_eq!(
            parse_killer("gavgrav_27 получает от цели объект279_45 3,296,687 ед. урона.")
                .as_deref(),
            Some("объект279_45")
        );
        // Верхняя строка, где игрок сам бил этого игрока, не подменяет убийцу.
        let chat = "объект279_45 получает от цели gavgrav_27 500 ед. урона.\n\
                    gavgrav_27 получает от цели объект279_45 3,296,687 ед. урона.";
        assert_eq!(parse_killer(chat).as_deref(), Some("объект279_45"));
        // Минус перед числом урона и второй вариант ника сохраняются.
        assert_eq!(
            parse_killer("gavgrav_27 получает от цели объект261_45 -2,147,483,648 ед. урона.")
                .as_deref(),
            Some("объект261_45")
        );
    }

    #[test]
    fn parse_killer_skips_bottom_self_damage_and_goes_up() {
        // Нижняя строка — самоурон игрока; идём вверх до ближайшей строки,
        // где жертва — игрок gavgrav_27, а атакующий — другой ник.
        let chat = "PaaRizTpaBmaя_45 получает от цели gavgrav_27 50000 ед. урона.\n\
                    gavgrav_27 получает от цели PaaRizTpaBmaя_45 1,480,960 ед. урона.\n\
                    gavgrav_27 получает от цели gavgrav_27 500 ед. урона.";
        assert_eq!(parse_killer(chat).as_deref(), Some("PaaRizTpaBmaя_45"));
        // Если выше тоже только самоурон — убийца не определён (не сам игрок).
        let self_only = "gavgrav_27 получает от цели gavgrav_27 500 ед. урона.";
        assert_eq!(parse_killer(self_only), None);
    }

    #[test]
    fn parse_killer_ocr_garbage_english_transliteration() {
        // Текущий скриншот: английский движок транслитерировал русские слова.
        assert_eq!(
            parse_killer("375 nonyqaeT OT qenTv Tippi 1,354,945 ea. YPHA.").as_deref(),
            Some("Tippi")
        );
        // С минусом перед числом — тот же ник.
        assert_eq!(
            parse_killer("123 получает от цели DarkKnight -50,000 ед. урона.").as_deref(),
            Some("DarkKnight")
        );
        // Мусорная строка с U+FFFD и CJK вокруг «Tippi 1,354,945».
        assert_eq!(
            parse_killer(
                "375 \u{FFFD}\u{FFFD}\u{FFFD} 楫\u{FFFD} Tippi 1,354,945 \u{FFFD}\u{FFFD} ед. урона."
            )
            .as_deref(),
            Some("Tippi")
        );
        // Структурный fallback без фразы: ник + число урона + маркер.
        assert_eq!(
            parse_killer("375 ??? Tippi 1,354,945 ea. YPHA.").as_deref(),
            Some("Tippi")
        );
        // Крупное число с разделителем тысяч без маркера — тоже ник.
        assert_eq!(
            parse_killer("\u{FFFD} Tippi 1,354,945").as_deref(),
            Some("Tippi")
        );
        // Кириллический ник.
        assert_eq!(
            parse_killer("123 nonyqaeT OT qenTv Тёмный 50,000 ед. урона.").as_deref(),
            Some("Тёмный")
        );
        // Число урона без ника (перед ним только служебные слова) → None.
        assert_eq!(
            parse_killer("375 получает от цели 1,354,945 ед. урона."),
            None
        );
        assert_eq!(
            parse_killer("375 nonyqaeT OT qenTv 1,354,945 ea. YPHA."),
            None
        );
        // Строка без урона/ника → None.
        assert_eq!(parse_killer("просто строка без урона"), None);
        assert_eq!(parse_killer("375 Tippi"), None);
    }

    #[test]
    fn clean_ocr_text_strips_garbage_keeps_letters() {
        let s = clean_ocr_text("375 \u{FFFD}楫\u{FFFD} Tippi 1,354,945 ед. урона.");
        assert!(!s.contains('\u{FFFD}'));
        assert!(!s.contains('楫'));
        assert!(s.contains("Tippi 1,354,945 ед. урона."));
        assert!(clean_ocr_text("Вы погибли от Барон Сир. <7>").contains("погибли от"));
    }

    #[test]
    fn parse_engine_sections_keeps_engines_separate() {
        let stdout = "@@OCR_BEGIN lang=ru@@\n375 ��� Tippi 1,354,945\n@@OCR_END@@\n\
                      @@OCR_BEGIN lang=en-US@@\n375 nonyqaeT OT qenTv Tippi 1,354,945 ea. YPHA.\n@@OCR_END@@\n";
        let e = parse_engine_sections(stdout);
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].0, "ru");
        assert_eq!(e[1].0, "en-US");
        assert!(e[0].1.contains("Tippi"));
        assert!(e[1].1.contains("nonyqaeT"));
        // pick_killer: каждый движок парсится отдельно; побеждает кандидат
        // с меньшим количеством мусора.
        let ru = (
            "ru".to_string(),
            "375 \u{FFFD}楫\u{FFFD} Tippi 1,354,945 ед. урона.".to_string(),
        );
        let en = (
            "en-US".to_string(),
            "375 nonyqaeT OT qenTv Tippi 1,354,945 ea. YPHA.".to_string(),
        );
        let picked = pick_killer(&[ru.clone(), en.clone()]).unwrap();
        assert_eq!(picked, ("en-US".to_string(), "Tippi".to_string()));
        // Если ru ничего не дал — берётся en-US.
        let ru_empty = ("ru".to_string(), "\u{FFFD}楫\u{FFFD}".to_string());
        let picked2 = pick_killer(&[ru_empty, en]).unwrap();
        assert_eq!(picked2, ("en-US".to_string(), "Tippi".to_string()));
        // Оба чистые — при равенстве выбирается первый (ru).
        let ru_ok = (
            "ru".to_string(),
            "375 получает от цели Tippi 1,354,945 ед. урона.".to_string(),
        );
        let en_ok = (
            "en-US".to_string(),
            "375 nonyqaeT OT qenTv Tippi 1,354,945 ea. YPHA.".to_string(),
        );
        let picked3 = pick_killer(&[ru_ok, en_ok]).unwrap();
        assert_eq!(picked3.0, "ru");
        assert_eq!(picked3.1, "Tippi");
        // Нет секций — пусто.
        assert!(parse_engine_sections("просто текст").is_empty());
    }

    #[test]
    fn garbage_count_counts_fffd_and_cjk() {
        assert_eq!(garbage_count("abc 123"), 0);
        assert_eq!(garbage_count("a\u{FFFD}楫b"), 2);
        assert_eq!(garbage_count("обычный текст"), 0);
    }

    #[test]
    fn extract_frame_parses_diag_frame_line() {
        let stderr =
            "diag prep invert=1 mean=51\ndiag frame src=820x150 proc=2492x482 pad=16 factor=3\n";
        assert_eq!(
            extract_frame(stderr),
            ("820x150".to_string(), "2492x482".to_string())
        );
        // Нет строки frame — пустые строки.
        assert_eq!(
            extract_frame("diag langs=[ru]\n"),
            (String::new(), String::new())
        );
    }

    #[test]
    fn lang_report_shows_real_tag_and_mismatch() {
        // Обычный случай: тег из итоговой diag-строки.
        let ok = "diag engine=yes lang=ru available=[en-US, ru]\n";
        assert_eq!(lang_report(ok, "Русский"), "ru");
        let ok_en = "diag engine=yes lang=en-US available=[en-US, ru]\n";
        assert_eq!(lang_report(ok_en, "English"), "en-US");
        // «Авто» — без проверки семейства.
        assert_eq!(lang_report(ok, "Авто"), "ru");
        // Фолбэк на diag pick, если итоговой строки нет.
        let pick = "diag pick=en-US created=yes\n";
        assert_eq!(lang_report(pick, "English"), "en-US");
        // Движок для запрошенного языка не создан — явное предупреждение.
        let mismatch = "diag langs=[en-US, ru]\ndiag pick=en-US created=yes\n";
        let rep = lang_report(mismatch, "Русский");
        assert!(rep.contains("en-US"));
        assert!(rep.contains("не создан"));
        assert!(rep.contains("Русский"));
    }

    #[test]
    fn disabled_flag_never_calls_ocr() {
        // Валидный кадр: при enabled=false должно вернуться (None, None) БЕЗ
        // вызова OCR (процесс PowerShell не запускается, файл BMP не пишется).
        let img = vec![40u8; 64 * 64 * 4];
        assert_eq!(detect_killer(false, &img, 64, 64, "Авто"), (None, None));
    }

    #[test]
    fn pick_lang_tag_pref_ru_en() {
        let tags: Vec<String> = ["en-US", "ru"].iter().map(|s| s.to_string()).collect();
        // «ru» — первый тег на ru* (не требуем точный тег «ru-RU»).
        assert_eq!(pick_lang_tag(&tags, "ru"), Some("ru".to_string()));
        // «en» — первый тег на en*.
        assert_eq!(pick_lang_tag(&tags, "en"), Some("en-US".to_string()));
        // UI-метки и старые теги конфига тоже нормализуются.
        assert_eq!(pick_lang_tag(&tags, "Русский"), Some("ru".to_string()));
        assert_eq!(pick_lang_tag(&tags, "English"), Some("en-US".to_string()));
        // Порядок внутри семьи: побеждает первый в списке.
        let tags2: Vec<String> = ["ru-BY", "ru-RU"].iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_lang_tag(&tags2, "ru"), Some("ru-BY".to_string()));
    }

    #[test]
    fn pick_lang_tag_auto_order_rules() {
        let mk = |v: &[&str]| -> Vec<String> { v.iter().map(|s| s.to_string()).collect() };
        // auto: ru* приоритетнее en*.
        assert_eq!(
            pick_lang_tag(&mk(&["en-US", "ru"]), "auto"),
            Some("ru".to_string())
        );
        // auto: be* раньше uk*, uk* раньше en*.
        assert_eq!(
            pick_lang_tag(&mk(&["uk-UA", "be-BY", "en-US"]), "auto"),
            Some("be-BY".to_string())
        );
        assert_eq!(
            pick_lang_tag(&mk(&["uk-UA", "en-US"]), "auto"),
            Some("uk-UA".to_string())
        );
        // Нет ru/be/uk — берём en*.
        assert_eq!(
            pick_lang_tag(&mk(&["de-DE", "en-US"]), "auto"),
            Some("en-US".to_string())
        );
        // Ни одной семьи — первый доступный тег.
        assert_eq!(
            pick_lang_tag(&mk(&["de-DE", "fr-FR"]), "auto"),
            Some("de-DE".to_string())
        );
        // Пустое предпочтение / неизвестное — поведение auto.
        assert_eq!(
            pick_lang_tag(&mk(&["en-US"]), ""),
            Some("en-US".to_string())
        );
        assert_eq!(
            pick_lang_tag(&mk(&["en-US"]), "Авто"),
            Some("en-US".to_string())
        );
        assert_eq!(
            pick_lang_tag(&mk(&["en-US"]), "xx-XX"),
            Some("en-US".to_string())
        );
        // Пустой список тегов — None.
        assert_eq!(pick_lang_tag(&[], "auto"), None);
        assert_eq!(pick_lang_tag(&[], "ru"), None);
    }

    #[test]
    fn extract_chosen_langs_parses_diag_line() {
        // Последняя строка «diag engine=yes lang=... lang2=...» побеждает.
        let stderr = "diag engine=1 lang=ru-RU text-len=42\n\
                      diag engine=2 lang=en-US text-len=15\n\
                      diag engine=yes lang=ru-RU lang2=en-US\n";
        assert_eq!(extract_chosen_langs(stderr.as_bytes()), "ru-RU + en-US");
        // Без второго движка — только lang.
        let stderr = "diag engine=1 lang=ru text-len=7\ndiag engine=yes lang=ru\n";
        assert_eq!(extract_chosen_langs(stderr.as_bytes()), "ru");
        // Пустой stderr / нет диагностики — пустая строка.
        assert_eq!(extract_chosen_langs(b""), "");
        assert_eq!(extract_chosen_langs(b"whatever\n"), "");
    }

    #[test]
    fn format_ocr_error_engine_null_lists_langs_and_hr() {
        let stderr = "diag ps=5.1 apartment=STA\ndiag langs=[en-US, ru]\n\
                      diag try tag=ru created=no hr=0x80070005 msg=access denied\n\
                      diag pick=- created=no hr=0x80070005\n\
                      diag engine=null available=[en-US, ru]\n";
        let msg = format_ocr_error(Some(3), stderr);
        assert!(msg.contains("Не удалось создать OCR-движок ни для одного языка"));
        assert!(msg.contains("HRESULT: 0x80070005"));
        assert!(msg.contains("Доступные языки OCR: [en-US, ru]"));
        assert!(msg.contains("Windows OCR недоступен в этом приложении"));
        assert!(msg.contains("Windows.Media.Ocr"));
        assert_eq!(available_langs_from_error(&msg), "en-US, ru");
    }

    #[test]
    fn format_ocr_error_other_failure_keeps_diag() {
        let stderr = "diag langs=[en-US, ru]\ndiag wait-failed status=0 hr=0x80004005 msg=boom\n";
        let msg = format_ocr_error(Some(4), stderr);
        assert!(msg.contains("код Some(4)"));
        assert!(msg.contains("доступные языки OCR: [en-US, ru]"));
        assert!(msg.contains("diag wait-failed"));
        assert!(!msg.contains("Не удалось создать OCR-движок ни для одного языка"));
        assert_eq!(available_langs_from_error(&msg), "en-US, ru");
    }

    #[test]
    fn extract_available_langs_and_hr() {
        let stderr = "diag langs=[ru]\ndiag exception hr=0x8007007e msg=x\n";
        assert_eq!(extract_available_langs(stderr), Some("ru".to_string()));
        assert_eq!(extract_hr(stderr), Some("0x8007007e".to_string()));
        assert_eq!(extract_available_langs("diag langs=[]\n"), None);
        assert_eq!(extract_hr("no hr here\n"), None);
    }

    #[test]
    fn bmp_header_is_valid_and_encodes_in_memory() {
        let (w, h) = (7usize, 4usize); // 7*3=21 → padding 3 байта на строку
        let mut img = vec![0u8; w * h * 4];
        for px in img.chunks_exact_mut(4) {
            // BGRA: alpha=0 (как GDI), цвет B=10, G=20, R=30.
            px.copy_from_slice(&[10, 20, 30, 0]);
        }
        let data = encode_bmp(&img, w, h).expect("encode_bmp");
        assert_eq!(&data[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(data[18..22].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(data[22..26].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(data[28..30].try_into().unwrap()), 24);
        let row_pad = (4 - (w * 3) % 4) % 4;
        assert_eq!(row_pad, 3);
        assert_eq!(data.len(), 54 + (w * 3 + row_pad) * h);
        // 24-бит BMP хранит пиксель как B,G,R (не R,G,B) и строки снизу вверх.
        assert_eq!(&data[54..57], &[10, 20, 30]);
        assert_eq!(&data[54 + w * 3..54 + w * 3 + row_pad], &[0, 0, 0]);
        // Никаких файлов: функция возвращает Vec<u8> и не трогает диск.
        assert_eq!(
            encode_bmp(&[], 7, 4).unwrap_err(),
            "кадр чата слишком мал для BMP"
        );
    }

    #[test]
    fn base64_utf16le_encodes_for_encoded_command() {
        assert_eq!(base64_utf16le("AB"), "QQBCAA==");
        assert_eq!(base64_utf16le("Я"), "LwQ=");
    }

    #[test]
    fn preprocess_inverts_dark_frame_sets_alpha_and_has_both_poles() {
        // Тёмный фон (как чат L2), светлый текст, alpha=0 как в GDI-буфере.
        let (w, h) = (40usize, 12usize);
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let light = y >= 4 && y < 8 && x >= 4 && x < 36;
                let v = if light { 220u8 } else { 30u8 };
                bgra[i] = v;
                bgra[i + 1] = v;
                bgra[i + 2] = v;
                bgra[i + 3] = 0; // alpha=0
            }
        }
        let p = preprocess_bgra(&bgra, w, h);
        assert!(p.invert, "тёмный фон должен инвертироваться");
        assert!(p.stats.contains("до: min="));
        // Текст (полоса) занимает ~33% кадра → тёмных пикселей заметно больше 1%.
        assert!(p.dark_pct > 1.0, "тёмных {}%", p.dark_pct);
        assert!(p.dark_pct < 90.0, "тёмных {}%", p.dark_pct);
        assert!(p.pixels.chunks_exact(4).all(|px| px[3] == 255));
        // Фон (тёмный в исходнике) после инверсии/растяжки — белый (255),
        // текст (светлый в исходнике) — чёрный (0), а не наоборот.
        let bg = (0 * w + 0) * 4;
        let txt = (5 * w + 10) * 4;
        assert!(
            p.pixels[bg] >= 250,
            "фон должен быть белым, а не {}",
            p.pixels[bg]
        );
        assert!(
            p.pixels[txt] <= 5,
            "текст должен быть чёрным, а не {}",
            p.pixels[txt]
        );
    }

    #[test]
    fn preprocess_keeps_sparse_text_on_colored_chat_bg() {
        // Реалистичный L2-чат: тёмно-зелёный фон, редкие строки цветного
        // текста (жёлтый/бирюзовый) — ~2% пикселей. Проверяем, что текст не
        // стирается (тёмных ≥1%), а фон белый.
        let (w, h) = (744usize, 371usize);
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let (r, g, b) = (20u8, 42u8, 26u8); // тёмно-зелёный фон L2
                let on_text = (y % 40 < 12) && (x % 6 < 4) && (x > 40) && (x < 700) && (y < 300);
                let (r, g, b) = if on_text {
                    if (y / 40) % 2 == 0 {
                        (230, 210, 120)
                    } else {
                        (110, 220, 215)
                    }
                } else {
                    (r, g, b)
                };
                bgra[i] = b;
                bgra[i + 1] = g;
                bgra[i + 2] = r;
                bgra[i + 3] = 0;
            }
        }
        let p = preprocess_bgra(&bgra, w, h);
        assert!(p.invert);
        assert!(p.dark_pct >= 1.0, "тёмных {}% — текст стёрт", p.dark_pct);
        assert!(
            p.dark_pct <= 60.0,
            "тёмных {}% — подозрительно много",
            p.dark_pct
        );
        // Угол кадра (фон) — белый.
        assert!(
            p.pixels[0] >= 250,
            "фон {} — должен быть белым",
            p.pixels[0]
        );
    }

    #[test]
    fn recognize_text_rejects_wiped_frame() {
        // Однотонный кадр (нет текста): предобработка даёт 0% тёмных —
        // кадр в OCR не отдаётся, возвращается понятная ошибка.
        let (w, h) = (64usize, 32usize);
        let bgra = vec![0u8; w * h * 4];
        let err = match recognize_text(&bgra, w, h, "auto") {
            Ok(_) => panic!("однотонный кадр не должен проходить в OCR"),
            Err(e) => e,
        };
        assert!(
            err.contains("Предобработка стёрла текст"),
            "ожидалась ошибка о стёртом тексте, получено: {err}"
        );
    }

    #[test]
    fn upscale_and_pad_grows_small_crop_and_adds_white_border() {
        let (w, h) = (900usize, 300usize);
        let px = vec![128u8; w * h * 4];
        let (out, pw, ph, factor) = upscale_and_pad(&px, w, h);
        assert_eq!(factor, 2.0);
        assert_eq!((pw, ph), (1832, 632));
        assert_eq!(out.len(), pw * ph * 4);
        // Угол — белое поле (padding 16 px).
        assert_eq!(&out[0..4], &[255, 255, 255, 255]);
        let mid = ((ph / 2) * pw + pw / 2) * 4;
        assert_eq!(out[mid], 128);
    }

    #[test]
    fn run_process_with_stdin_feeds_payload_and_captures_output() {
        // Регрессия: без Stdio::piped() wait_with_output() возвращал пустые
        // буферы, а stdin-payload (bootstrap + скрипт + BMP) должен доходить
        // до дочернего процесса целиком.
        let mut cmd = std::process::Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-Command",
            "$s = [Console]::In.ReadToEnd(); [Console]::Out.Write('out:' + $s); [Console]::Error.Write('err-line')",
        ]);
        let out = run_process_with_stdin(cmd, b"in-payload".to_vec(), Duration::from_secs(10))
            .expect("run_process_with_stdin");
        assert!(out.status.success(), "status {:?}", out.status);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("out:in-payload"),
            "stdout: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("err-line"),
            "stderr: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
