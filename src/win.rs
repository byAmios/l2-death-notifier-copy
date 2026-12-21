//! Минимальные привязки к Win32: поиск окна Lineage II, захват области экрана
//! в оперативную память и локальное время. Никаких файлов на диск не пишется.

#![allow(non_snake_case, clippy::missing_safety_doc)]

use std::ffi::c_void;

type HWND = *mut c_void;
type HDC = *mut c_void;
type HBITMAP = *mut c_void;
type HGDIOBJ = *mut c_void;
pub type HANDLE = *mut c_void;

/// Win32 HGDI_ERROR = ((HGDIOBJ)-1): указатель со всеми единицами в битах.
/// GDI-функции (например, SelectObject) возвращают его при сбое.
const HGDI_ERROR: HGDIOBJ = !0isize as HGDIOBJ;
type BOOL = i32;
type LPARAM = isize;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
struct BITMAPINFOHEADER {
    biSize: u32,
    biWidth: i32,
    biHeight: i32,
    biPlanes: u16,
    biBitCount: u16,
    biCompression: u32,
    biSizeImage: u32,
    biXPelsPerMeter: i32,
    biYPelsPerMeter: i32,
    biClrUsed: u32,
    biClrImportant: u32,
}

#[repr(C)]
struct BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER,
    bmiColors: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SYSTEMTIME {
    wYear: u16,
    wMonth: u16,
    wDayOfWeek: u16,
    wDay: u16,
    wHour: u16,
    wMinute: u16,
    wSecond: u16,
    wMilliseconds: u16,
}

const SRCCOPY: u32 = 0x00CC_0020;
const CAPTUREBLT: u32 = 0x4000_0000;
const BI_RGB: u32 = 0;
const DIB_RGB_COLORS: u32 = 0;
const GA_ROOT: u32 = 2;
const SW_RESTORE: i32 = 9;
const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
/// Win32 GetLastError == 183: именованный объект уже существует.
pub const ERROR_ALREADY_EXISTS: u32 = 183;
const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(
        lpEnumFunc: Option<unsafe extern "system" fn(HWND, LPARAM) -> BOOL>,
        lParam: LPARAM,
    ) -> BOOL;
    fn GetClassNameW(hWnd: HWND, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn GetWindowTextW(hWnd: HWND, lpString: *mut u16, nMaxCount: i32) -> i32;
    fn IsWindowVisible(hWnd: HWND) -> BOOL;
    fn IsIconic(hWnd: HWND) -> BOOL;
    fn GetClientRect(hWnd: HWND, lpRect: *mut RECT) -> BOOL;
    fn ClientToScreen(hWnd: HWND, lpPoint: *mut POINT) -> BOOL;
    fn WindowFromPoint(point: POINT) -> HWND;
    fn GetAncestor(hWnd: HWND, gaFlags: u32) -> HWND;
    fn GetWindowThreadProcessId(hWnd: HWND, lpdwProcessId: *mut u32) -> u32;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn GetDC(hWnd: HWND) -> HDC;
    fn ReleaseDC(hWnd: HWND, hDC: HDC) -> i32;
    fn SetProcessDpiAwarenessContext(value: isize) -> BOOL;
    fn SetProcessDPIAware() -> BOOL;
    fn ShowWindow(hWnd: HWND, nCmdShow: i32) -> BOOL;
    fn SetForegroundWindow(hWnd: HWND) -> BOOL;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(hdc: HDC) -> HDC;
    fn CreateDIBSection(
        hdc: HDC,
        pbmi: *const BITMAPINFO,
        usage: u32,
        ppvBits: *mut *mut c_void,
        hSection: HANDLE,
        offset: u32,
    ) -> HBITMAP;
    fn SelectObject(hdc: HDC, h: HGDIOBJ) -> HGDIOBJ;
    fn DeleteObject(ho: HGDIOBJ) -> BOOL;
    fn DeleteDC(hdc: HDC) -> BOOL;
    fn BitBlt(
        hdc: HDC,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        hdcSrc: HDC,
        x1: i32,
        y1: i32,
        rop: u32,
    ) -> BOOL;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(pvReserved: *mut c_void, dwCoInit: u32) -> i32;
    fn CoUninitialize();
}

/// COINIT_MULTITHREADED: многопоточная apartment COM (для рабочих потоков).
const COINIT_MULTITHREADED: u32 = 0;

/// Инициализирует COM (MTA) в текущем потоке; true — успех (S_OK).
/// Апартмент потока интерфейса НЕ можно использовать как гарантию: рабочий
/// поток, вызывающий OCR, обязан инициализировать COM сам — только так
/// WinRT-движок в дочернем процессе не получит сюрпризов при создании.
pub fn com_init_mta() -> bool {
    unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED) == 0 }
}

/// Деинициализирует COM в текущем потоке — только после успешной
/// `com_init_mta` (иначе счётчик apartment уйдёт в минус).
pub fn com_uninit() {
    unsafe { CoUninitialize() };
}

/// RAII-guard COM: снимает apartment (`CoUninitialize`) при выходе из scope —
/// даже при раннем `return` или panic. Создаётся ТОЛЬКО после успешной
/// `com_init_mta` (S_OK): если COM в потоке уже был инициализирован ранее
/// (S_FALSE), guard не владеет apartment'ом и при drop НЕ вызывает
/// `CoUninitialize` (иначе счётчик ушёл бы в минус). Не полагается на то, что
/// COM уже инициализирован в UI-потоке — рабочий поток инициализирует сам.
pub struct ComGuard {
    owns_apartment: bool,
}

impl ComGuard {
    /// Инициализирует COM (MTA) в текущем потоке и возвращает guard.
    /// `Some` — guard владеет apartment'ом (снимет при drop); `None` — COM в
    /// потоке уже был инициализирован (drop ничего не делает).
    pub fn new_mta() -> Option<ComGuard> {
        if com_init_mta() {
            Some(ComGuard { owns_apartment: true })
        } else {
            None
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owns_apartment {
            com_uninit();
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocalTime(lpSystemTime: *mut SYSTEMTIME);
    fn CreateMutexW(lpMutexAttributes: *const c_void, bInitialOwner: BOOL, lpName: *const u16) -> HANDLE;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
    fn GetLastError() -> u32;
    fn MoveFileExW(lpExistingFileName: *const u16, lpNewFileName: *const u16, dwFlags: u32) -> BOOL;
    fn OpenProcess(dwDesiredAccess: u32, bInheritHandle: BOOL, dwProcessId: u32) -> HANDLE;
    fn QueryFullProcessImageNameW(
        hProcess: HANDLE,
        dwFlags: u32,
        lpExeName: *mut u16,
        lpdwSize: *mut u32,
    ) -> BOOL;
}

/// Создаёт или открывает именованный мьютекс (пространство имён `Local\`).
/// Возвращает `(created, handle)`: `created == true` — мьютекс новый для
/// сессии (этот процесс первый); `false` — `GetLastError() ==
/// ERROR_ALREADY_EXISTS`, копия уже работает. Handle держится до закрытия
/// guard'ом / выходом процесса (ОС освободит и при падении).
pub fn create_named_mutex(name: &str) -> (bool, HANDLE) {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
        let created = GetLastError() != ERROR_ALREADY_EXISTS;
        (created, handle)
    }
}

/// Закрывает handle мьютекса. Не обязательно при выходе (ОС освободит сама),
/// но аккуратно для guard'а.
pub fn close_handle(handle: HANDLE) {
    if !handle.is_null() {
        unsafe { CloseHandle(handle) };
    }
}

struct TitleCtx {
    title: Vec<u16>,
    found: HWND,
}

unsafe extern "system" fn find_title_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut TitleCtx);
    let mut buf = [0u16; 256];
    let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if len > 0 && buf[..len as usize] == ctx.title[..] {
        ctx.found = hwnd;
        return 0;
    }
    1
}

/// Находит верхнее окно по точному заголовку (включая скрытые — окно,
/// свёрнутое в трей) и выводит его на передний план: SW_RESTORE +
/// SetForegroundWindow. Возвращает true, если окно найдено и показано.
pub fn activate_window_by_title(title: &str) -> bool {
    let mut ctx = TitleCtx {
        title: title.encode_utf16().collect(),
        found: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(find_title_proc), &mut ctx as *mut TitleCtx as LPARAM);
        if ctx.found.is_null() {
            return false;
        }
        ShowWindow(ctx.found, SW_RESTORE);
        SetForegroundWindow(ctx.found);
        true
    }
}

/// Заменяет целевой файл исходным (Windows): `MoveFileExW` с
/// MOVEFILE_REPLACE_EXISTING — атомарная замена существующего config.json.
/// Используется атомарной записью настроек.
pub fn move_file_exw_replace(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    let wf: Vec<u16> = from.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let wt: Vec<u16> = to.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    let ok = unsafe { MoveFileExW(wf.as_ptr(), wt.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
    if ok != 0 {
        Ok(())
    } else {
        Err(format!("MoveFileExW: код ошибки {}", unsafe { GetLastError() }))
    }
}

/// Делает процесс DPI-осведомлённым, чтобы координаты окна и захват совпадали
/// в физических пикселях при любом масштабе Windows (100%, 125%, 150%, 200%).
pub fn enable_dpi_awareness() {
    unsafe {
        if SetProcessDpiAwarenessContext(-4) == 0 {
            // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2; на старых Windows — запасной вариант.
            let _ = SetProcessDPIAware();
        }
    }
}

#[derive(Clone, Debug)]
pub struct L2Window {
    pub hwnd: usize,
    pub pid: u32,
    /// Заголовок окна — к нему привязана ручная область сканирования.
    pub title: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub client_w: i32,
    pub client_h: i32,
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn process_image_name(pid: u32) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }

    let mut path = vec![0u16; 32_768];
    let mut size = path.len() as u32;
    let succeeded = unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut size) };
    unsafe { CloseHandle(process) };
    if succeeded == 0 || size == 0 || size as usize > path.len() {
        return None;
    }

    let path = String::from_utf16_lossy(&path[..size as usize]);
    path.rsplit(|c| c == '\\' || c == '/')
        .next()
        .map(str::to_lowercase)
        .filter(|name| !name.is_empty())
}

fn is_game_process_name(name: &str) -> bool {
    let name = name.to_lowercase();
    name == "l2.exe" || name.starts_with("l2") || name.contains("lineage")
}

unsafe fn inspect_window(hwnd: HWND) -> Option<L2Window> {
    if hwnd.is_null() || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return None;
    }

    let mut class_buf = [0u16; 256];
    let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
    let class = if class_len > 0 {
        wide_to_string(&class_buf[..class_len as usize])
    } else {
        String::new()
    };

    let mut title_buf = [0u16; 256];
    let title_len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
    let title = if title_len > 0 {
        wide_to_string(&title_buf[..title_len as usize])
    } else {
        String::new()
    };

    let class_match = class.eq_ignore_ascii_case("l2UnrealWWindowsViewportWindow");
    let title_match = title.to_lowercase().contains("lineage ii");
    if !class_match && !title_match {
        return None;
    }

    let mut rect = RECT::default();
    if GetClientRect(hwnd, &mut rect) == 0 {
        return None;
    }
    let client_w = rect.right - rect.left;
    let client_h = rect.bottom - rect.top;
    if client_w < 640 || client_h < 480 {
        return None;
    }

    let mut origin = POINT::default();
    if ClientToScreen(hwnd, &mut origin) == 0 {
        return None;
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == 0 {
        return None;
    }
    if !class_match && !process_image_name(pid).is_some_and(|name| is_game_process_name(&name)) {
        return None;
    }

    Some(L2Window {
        hwnd: hwnd as usize,
        pid,
        title,
        origin_x: origin.x,
        origin_y: origin.y,
        client_w,
        client_h,
    })
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = &mut *(lparam as *mut Vec<L2Window>);
    if let Some(w) = inspect_window(hwnd) {
        out.push(w);
    }
    1
}

/// Возвращает все видимые развёрнутые окна клиента Lineage II.
pub fn find_l2_windows() -> Vec<L2Window> {
    let mut out: Vec<L2Window> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_windows_proc), &mut out as *mut Vec<L2Window> as LPARAM);
    }
    out.sort_by_key(|w| (w.origin_x, w.origin_y, w.hwnd));
    out
}

struct FindWindowCtx {
    pid: u32,
    title: String,
    found: Option<usize>,
}

unsafe extern "system" fn find_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut FindWindowCtx);
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid != ctx.pid {
        return 1;
    }
    let mut buf = [0u16; 256];
    let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if len <= 0 {
        return 1;
    }
    let title = wide_to_string(&buf[..len as usize]);
    if title == ctx.title {
        ctx.found = Some(hwnd as usize);
        return 0;
    }
    1
}

/// Находит окно процесса `pid` с точным заголовком `title` (включая скрытые окна).
pub fn find_window_by_pid_and_title(pid: u32, title: &str) -> Option<usize> {
    let mut ctx = FindWindowCtx {
        pid,
        title: title.to_string(),
        found: None,
    };
    unsafe {
        let _ = EnumWindows(
            Some(find_window_proc),
            &mut ctx as *mut FindWindowCtx as LPARAM,
        );
    }
    ctx.found
}

/// Проверяет, что в экранной точке (x, y) верхним окном является именно окно L2 `hwnd`.
pub fn is_l2_on_top_at(hwnd: usize, x: i32, y: i32) -> bool {
    unsafe {
        let hit = WindowFromPoint(POINT { x, y });
        if hit.is_null() {
            return false;
        }
        let root = GetAncestor(hit, GA_ROOT);
        root as usize == hwnd
    }
}

/// Снимок прямоугольной области экрана в память (BGRA, top-down).
pub struct CapturedImage {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

/// Захватывает область экрана (x, y, width, height) через GDI BitBlt.
/// Возвращает None, если область выходит за пределы виртуального рабочего стола
/// или GDI не смог создать совместимый буфер.
pub fn capture_screen_region(x: i32, y: i32, width: i32, height: i32) -> Option<CapturedImage> {
    if width <= 0 || height <= 0 || width > 16384 || height > 16384 {
        return None;
    }
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw <= 0 || vh <= 0 {
            return None;
        }
        // Область должна целиком помещаться в виртуальный экран.
        if x < vx || y < vy || x + width > vx + vw || y + height > vy + vh {
            return None;
        }

        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [0; 3],
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return None;
        }

        let old = SelectObject(mem_dc, bmp);
        if old.is_null() || old == HGDI_ERROR {
            // SelectObject не удался: bmp не вписан в mem_dc. Продолжать нельзя —
            // это утечка GDI и неверный снимок; освобождаем ресурсы и выходим.
            DeleteObject(bmp);
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return None;
        }
        let mut ok = BitBlt(mem_dc, 0, 0, width, height, screen_dc, x, y, SRCCOPY | CAPTUREBLT);
        if ok == 0 {
            ok = BitBlt(mem_dc, 0, 0, width, height, screen_dc, x, y, SRCCOPY);
        }

        let result = if ok != 0 {
            let len = (width as usize) * (height as usize) * 4;
            let slice = std::slice::from_raw_parts(bits as *const u8, len);
            Some(CapturedImage {
                width: width as usize,
                height: height as usize,
                bgra: slice.to_vec(),
            })
        } else {
            None
        };

        // old гарантированно валиден (проверено выше) — восстанавливаем безусловно.
        SelectObject(mem_dc, old);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        result
    }
}

/// Локальное время ЧЧ:ММ:СС.
pub fn local_time_hms() -> String {
    let mut st = SYSTEMTIME::default();
    unsafe {
        GetLocalTime(&mut st);
    }
    format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond)
}

#[cfg(test)]
mod tests {
    use super::is_game_process_name;

    #[test]
    fn game_process_name_matches_lineage_clients_only() {
        for name in ["l2.exe", "l2_client.exe", "lineage2.exe"] {
            assert!(
                is_game_process_name(name),
                "{name} должен считаться клиентом L2"
            );
        }
        for name in [
            "chrome.exe",
            "firefox.exe",
            "msedge.exe",
            "discord.exe",
            "notepad.exe",
            "code.exe",
        ] {
            assert!(
                !is_game_process_name(name),
                "{name} не должен считаться клиентом L2"
            );
        }
    }
}
