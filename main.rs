// vega-frame: лёгкая генерация промежуточных кадров (x2) и масштабирование для Windows 10.
// Захват: Windows Graphics Capture (крейт windows-capture). Рендер: Direct3D 11 + DXGI flip model.
//
// Архитектура:
//   * поток захвата (WGC) копирует каждый новый кадр окна игры в одну GPU-текстуру-слот;
//   * поток рендера владеет своим topmost-окном вывода и swapchain (FLIP_DISCARD, 2 буфера);
//   * на каждый vsync-тик: если пришёл новый кадр — считаем optical flow (по требованию) и либо
//     показываем реальный кадр, либо сгенерированный промежуточный (blend_t = 0.5);
//   * если кадр не пришёл — показываем реальный последний кадр (без «залипания» артефактов).

mod shaders;

use std::ffi::{c_void, CString};
use std::mem::size_of;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, ID3DInclude, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11DepthStencilView, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC,
    D3D11_SAMPLER_DESC, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_FORMAT_R32_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIDevice1, IDXGIFactory2, IDXGIOutput, IDXGISwapChain1, DXGI_MWA_NO_ALT_ENTER,
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HBRUSH, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowLongPtrW, IsWindowVisible,
    LoadCursorW, PeekMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WNDCLASSW, CS_HREDRAW, CS_VREDRAW, GWL_EXSTYLE, HICON, IDC_ARROW, LWA_ALPHA,
    MSG, PM_REMOVE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use windows_capture::capture::{Context, GraphicsCaptureApiError, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

type AnyError = Box<dyn std::error::Error + Send + Sync>;
type AnyResult<T> = Result<T, AnyError>;

// ---------------------------------------------------------------------------
// Настройки алгоритма генерации кадров
// ---------------------------------------------------------------------------

/// Размер блока даунсэмплинга яркости (в пикселях исходного кадра).
const FLOW_BLOCK: u32 = 8;
/// Радиус поиска движения в ячейках даунсэмплированного изображения (4 * 8 = 32 px).
const FLOW_RADIUS: u32 = 4;
/// Штраф за смещение (в единицах средней SAD по яркости 0..1): подавляет ложное движение.
const FLOW_PENALTY: f32 = 0.02;

// Горячие клавиши (RegisterHotKey на окне рендера).
const HOTKEY_QUIT: i32 = 1;
const HOTKEY_TOGGLE: i32 = 2;
const VK_Q: u32 = 0x51;
const VK_H: u32 = 0x48;

static QUIT_REQUEST: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------
// Константные буферы (должны совпадать с cbuffer в shaders.rs)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct FrameCb {
    texel_x: f32,
    texel_y: f32,
    blend_t: f32,
    motion: f32,
    frame_w: f32,
    frame_h: f32,
    pad0: f32,
    pad1: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FlowCb {
    dst_w: u32,
    dst_h: u32,
    src_w: u32,
    src_h: u32,
    radius: u32,
    block: u32,
    penalty: f32,
    pad: f32,
}

const _: () = assert!(size_of::<FrameCb>() == 32);
const _: () = assert!(size_of::<FlowCb>() == 32);

// ---------------------------------------------------------------------------
// Конфигурация и CLI
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Config {
    fg: bool,
    output: Option<(u32, u32)>,
}

#[derive(Clone, Copy)]
struct CaptureFlags {
    window: Window,
    config: Config,
}

struct Cli {
    fg: bool,
    window: Option<String>,
    delay: f64,
    output: Option<(u32, u32)>,
}

fn print_help() {
    println!(
        "vega-frame {} — генерация промежуточных кадров (x2) и масштабирование (WGC + Direct3D 11)\n\
\n\
Использование:\n\
  vega-frame.exe [--fg on|off] [--window <текст>] [--delay <сек>] [--output WxH]\n\
\n\
  --fg on|off      генерация промежуточных кадров (по умолчанию on)\n\
  --window <текст> окно игры: подстрока заголовка или имени процесса (без учёта регистра)\n\
  --delay <сек>    подождать N секунд (например, пока запустится игра) и затем взять\n\
                   окно на переднем плане\n\
  --output WxH     размер окна вывода; по умолчанию — размер монитора с игрой\n\
  --help, -h       эта справка\n\
\n\
Без --window и --delay показывается список доступных окон для выбора.\n\
Горячие клавиши: Ctrl+Alt+Q — выход, Ctrl+Alt+H — скрыть/показать оверлей.\n\
\n\
Рекомендуется запускать игру в безрамочном полноэкранном режиме (borderless).",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let lower = s.to_ascii_lowercase();
    let (w, h) = lower
        .split_once('x')
        .ok_or_else(|| format!("Неверный размер '{s}', ожидается WxH (например 1280x720)"))?;
    let w: u32 = w.parse().map_err(|_| format!("Неверная ширина в '{s}'"))?;
    let h: u32 = h.parse().map_err(|_| format!("Неверная высота в '{s}'"))?;
    if !(16..=16384).contains(&w) || !(16..=16384).contains(&h) {
        return Err(format!("Размер {w}x{h} вне диапазона 16..16384"));
    }
    Ok((w, h))
}

fn parse_args() -> Result<Cli, String> {
    let mut cli = Cli {
        fg: true,
        window: None,
        delay: 0.0,
        output: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fg" => {
                let v = args.next().ok_or("--fg требует значение on|off")?;
                cli.fg = match v.to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" | "yes" => true,
                    "off" | "0" | "false" | "no" => false,
                    _ => return Err(format!("--fg: неизвестное значение '{v}' (ожидается on|off)")),
                };
            }
            "--window" | "-w" => {
                cli.window = Some(args.next().ok_or("--window требует подстроку заголовка")?);
            }
            "--delay" => {
                let v = args.next().ok_or("--delay требует число секунд")?;
                let secs: f64 = v.parse().map_err(|_| format!("--delay: не число '{v}'"))?;
                if !secs.is_finite() || secs < 0.0 || secs > 600.0 {
                    return Err(format!("--delay: недопустимое значение '{v}'"));
                }
                cli.delay = secs;
            }
            "--output" => {
                let v = args.next().ok_or("--output требует размер WxH")?;
                cli.output = Some(parse_size(&v)?);
            }
            "--help" | "-h" => {
                print_help();
                std::process::exit(0);
            }
            other => return Err(format!("Неизвестный аргумент: {other} (см. --help)")),
        }
    }
    Ok(cli)
}

fn find_window_by_substr(substr: &str) -> AnyResult<Option<Window>> {
    // Сначала быстрый точный путь windows-capture, затем регистронезависимый поиск по
    // заголовку и имени процесса.
    if let Ok(w) = Window::from_contains_name(substr) {
        return Ok(Some(w));
    }
    let needle = substr.to_lowercase();
    for w in Window::enumerate()? {
        let title = w.title().unwrap_or_default().to_lowercase();
        let process = w.process_name().unwrap_or_default().to_lowercase();
        if title.contains(&needle) || process.contains(&needle) {
            return Ok(Some(w));
        }
    }
    Ok(None)
}

fn select_window(cli: &Cli) -> AnyResult<Window> {
    if let Some(sub) = &cli.window {
        return match find_window_by_substr(sub)? {
            Some(w) => Ok(w),
            None => Err(format!("Окно с подстрокой '{sub}' не найдено").into()),
        };
    }
    if cli.delay > 0.0 {
        // Пользователь запустил программу, переключился в игру, ждём --delay и берём foreground.
        return Ok(Window::foreground()?);
    }

    let mut shown: Vec<(Window, String, String)> = Vec::new();
    for w in Window::enumerate()? {
        let title = w.title().unwrap_or_default();
        let process = w.process_name().unwrap_or_default();
        if title.trim().is_empty() && process.trim().is_empty() {
            continue;
        }
        shown.push((w, title, process));
    }
    if shown.is_empty() {
        return Err("Доступных окон не найдено".into());
    }

    println!("Доступные окна:");
    for (i, (_, title, process)) in shown.iter().enumerate() {
        println!("  {:>2}. [{}] {}", i + 1, process, title);
    }
    println!("Введите номер окна или подстроку заголовка/процесса (Enter — окно на переднем плане):");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let input = line.trim();
    if input.is_empty() {
        return Ok(Window::foreground()?);
    }
    if let Ok(n) = input.parse::<usize>() {
        if n >= 1 && n <= shown.len() {
            return Ok(shown[n - 1].0);
        }
        return Err(format!("Номер окна {n} вне списка (1..{})", shown.len()).into());
    }
    if let Some(w) = find_window_by_substr(input)? {
        return Ok(w);
    }
    let needle = input.to_lowercase();
    if let Some((w, _, _)) = shown.iter().find(|(_, t, p)| {
        t.to_lowercase().contains(&needle) || p.to_lowercase().contains(&needle)
    }) {
        return Ok(*w);
    }
    Err(format!("Окно '{input}' не найдено").into())
}

// ---------------------------------------------------------------------------
// Общее состояние потока захвата и потока рендера
// ---------------------------------------------------------------------------

struct Slot {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    seq: u64,
}

struct Shared {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    quit: AtomicBool,
    slot: Mutex<Slot>,
}

struct Engine {
    shared: Arc<Shared>,
    window: Window,
    config: Config,
    render_started: bool,
    _render: Option<JoinHandle<()>>,
}

impl GraphicsCaptureApiHandler for Engine {
    type Flags = CaptureFlags;
    type Error = AnyError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        // Один и тот же immediate context используется двумя потоками (захват и рендер) —
        // включаем встроенную защиту D3D11 от одновременных вызовов.
        unsafe {
            if let Ok(mt) = ctx.device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let shared = Arc::new(Shared {
            device: ctx.device,
            context: ctx.device_context,
            quit: AtomicBool::new(false),
            slot: Mutex::new(Slot {
                texture: None,
                width: 0,
                height: 0,
                seq: 0,
            }),
        });
        Ok(Self {
            shared,
            window: ctx.flags.window,
            config: ctx.flags.config,
            render_started: false,
            _render: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.shared.quit.load(Ordering::Relaxed) {
            capture_control.stop();
            return Ok(());
        }

        let w = frame.width();
        let h = frame.height();
        if w == 0 || h == 0 {
            return Ok(());
        }

        // Копируем кадр WGC в единственную текстуру-слот под мьютексом.
        {
            let mut slot = self.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            let need_new = match &slot.texture {
                Some(_) => slot.width != w || slot.height != h,
                None => true,
            };
            if need_new {
                let tex = create_texture(
                    &self.shared.device,
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    0,
                )?;
                slot.texture = Some(tex);
                slot.width = w;
                slot.height = h;
            }
            if let Some(tex) = &slot.texture {
                unsafe {
                    self.shared.context.CopyResource(tex, frame.as_raw_texture());
                }
            }
            slot.seq = slot.seq.wrapping_add(1);
        }

        // Поток рендера стартует лениво — при первом кадре, когда уже известны размеры.
        if !self.render_started {
            self.render_started = true;
            let shared = self.shared.clone();
            let game_hwnd = self.window.as_raw_hwnd() as isize;
            let config = self.config;
            match thread::Builder::new()
                .name("vega-render".to_string())
                .spawn(move || {
                    if let Err(e) = run_render(shared.clone(), game_hwnd, config) {
                        eprintln!("[vega-frame] критическая ошибка рендера: {e}");
                        shared.quit.store(true, Ordering::Relaxed);
                        std::process::exit(1);
                    }
                    // Захват может ждать кадров в message-loop WGC, поэтому выходим сразу.
                    std::process::exit(0);
                }) {
                Ok(handle) => self._render = Some(handle),
                Err(e) => {
                    eprintln!("[vega-frame] не удалось создать поток рендера: {e}");
                    self.shared.quit.store(true, Ordering::Relaxed);
                    capture_control.stop();
                }
            }
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.shared.quit.store(true, Ordering::Relaxed);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Точка входа
// ---------------------------------------------------------------------------

fn run() -> AnyResult<()> {
    let cli = parse_args().map_err(|e| -> AnyError { e.into() })?;
    println!(
        "[vega-frame {}] генерация кадров x2 + масштабирование (WGC + Direct3D 11)",
        env!("CARGO_PKG_VERSION")
    );

    if cli.delay > 0.0 {
        println!("[vega-frame] ожидание {:.2} с...", cli.delay);
        thread::sleep(Duration::from_secs_f64(cli.delay));
    }

    let window = select_window(&cli)?;
    let title = window.title().unwrap_or_default();
    let process = window.process_name().unwrap_or_default();
    println!("[vega-frame] захват окна: «{}» (процесс: {})", title, process);

    // По возможности выводим игру на передний план (если окно было выбрано из списка).
    unsafe {
        let _ = SetForegroundWindow(HWND(window.as_raw_hwnd()));
    }
    thread::sleep(Duration::from_millis(250));

    let flags = CaptureFlags {
        window,
        config: Config {
            fg: cli.fg,
            output: cli.output,
        },
    };

    // На старых сборках Windows 10 отключение рамки/курсора может быть недоступно —
    // пробуем сначала «чистый» вариант, затем настройки по умолчанию.
    let attempts = [
        (
            DrawBorderSettings::WithoutBorder,
            CursorCaptureSettings::WithoutCursor,
        ),
        (DrawBorderSettings::Default, CursorCaptureSettings::Default),
    ];
    let mut last_error = String::new();
    for (border, cursor) in attempts {
        println!(
            "[vega-frame] старт захвата (рамка: {:?}, курсор: {:?})...",
            border, cursor
        );
        let settings = Settings::new(
            window,
            cursor,
            border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            flags,
        );
        match Engine::start(settings) {
            Ok(()) => return Ok(()),
            Err(GraphicsCaptureApiError::GraphicsCaptureApiError(e)) => {
                eprintln!(
                    "[vega-frame] WGC отклонил эти настройки ({e}); пробуем настройки по умолчанию"
                );
                last_error = e.to_string();
                continue;
            }
            Err(e) => {
                return Err(format!("Захват остановлен с ошибкой: {e}").into());
            }
        }
    }
    Err(format!("Не удалось запустить захват: {last_error}").into())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("[vega-frame] ошибка: {e}");
        eprintln!("Нажмите Enter, чтобы закрыть...");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Окно-оверлей и горячие клавиши
// ---------------------------------------------------------------------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            if id == HOTKEY_QUIT {
                QUIT_REQUEST.store(true, Ordering::Relaxed);
            } else if id == HOTKEY_TOGGLE {
                let visible = IsWindowVisible(hwnd).as_bool();
                let _ = ShowWindow(hwnd, if visible { SW_HIDE } else { SW_SHOWNOACTIVATE });
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            QUIT_REQUEST.store(true, Ordering::Relaxed);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn create_overlay_window(
    hinstance: HINSTANCE,
    class_name: PCWSTR,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> AnyResult<HWND> {
    let cursor = LoadCursorW(None, IDC_ARROW)?;
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: HICON(ptr::null_mut()),
        hCursor: cursor,
        hbrBackground: HBRUSH(ptr::null_mut()),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: class_name,
    };
    if RegisterClassW(&wc) == 0 {
        return Err("RegisterClassW не зарегистрировал класс окна".into());
    }
    let ex_style = WS_EX_TOPMOST
        | WS_EX_TOOLWINDOW
        | WS_EX_NOACTIVATE
        | WS_EX_TRANSPARENT
        | WS_EX_LAYERED;
    let hwnd = CreateWindowExW(
        ex_style,
        class_name,
        w!("Vega Frame"),
        WS_POPUP,
        x,
        y,
        w,
        h,
        None,
        None,
        Some(hinstance),
        None,
    )?;
    // Полностью непрозрачное layered-окно: WS_EX_TRANSPARENT делает его click-through.
    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    Ok(hwnd)
}

/// Убирает WS_EX_LAYERED | WS_EX_TRANSPARENT (fallback, если flip-swapchain не работает
/// с layered-окном).
unsafe fn strip_layered_style(hwnd: HWND) {
    let ex = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
    let new_ex = WINDOW_EX_STYLE(ex.0 & !(WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0));
    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex.0 as isize);
    let _ = SetWindowPos(
        hwnd,
        None,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
    );
}

// ---------------------------------------------------------------------------
// DXGI swapchain
// ---------------------------------------------------------------------------

unsafe fn make_swapchain(
    device: &ID3D11Device,
    hwnd: HWND,
    w: u32,
    h: u32,
) -> windows::core::Result<IDXGISwapChain1> {
    let factory = CreateDXGIFactory1::<IDXGIFactory2>()?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: w,
        Height: h,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: BOOL(0),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    let swapchain = factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None::<&IDXGIOutput>)?;
    let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
    Ok(swapchain)
}

// ---------------------------------------------------------------------------
// Шейдеры
// ---------------------------------------------------------------------------

struct Shaders {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cs_downsample: ID3D11ComputeShader,
    cs_flow: ID3D11ComputeShader,
    cs_smooth: ID3D11ComputeShader,
}

fn compile_shader(src: &str, target: &str) -> AnyResult<Vec<u8>> {
    let target_c = CString::new(target)?;
    let src_bytes = src.as_bytes();
    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let result = unsafe {
        D3DCompile(
            src_bytes.as_ptr() as *const c_void,
            src_bytes.len(),
            PCSTR(b"vega\0".as_ptr()),
            None,
            None::<&ID3DInclude>,
            PCSTR(b"main\0".as_ptr()),
            PCSTR(target_c.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob as *mut Option<ID3DBlob>,
            Some(&mut errors as *mut Option<ID3DBlob>),
        )
    };
    if let Err(e) = result {
        let detail = errors
            .as_ref()
            .map(|b| unsafe {
                slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())
            })
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .unwrap_or_default();
        return Err(format!("D3DCompile({target}): {e}\n{detail}").into());
    }
    let blob = blob.ok_or_else(|| format!("D3DCompile({target}) вернул пустой blob"))?;
    let bytes = unsafe {
        slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

fn compile_shaders(device: &ID3D11Device) -> AnyResult<Shaders> {
    let vs_code = compile_shader(shaders::VERTEX, "vs_5_0")?;
    let ps_code = compile_shader(shaders::PIXEL, "ps_5_0")?;
    let down_code = compile_shader(shaders::DOWNSAMPLE, "cs_5_0")?;
    let flow_code = compile_shader(shaders::FLOW, "cs_5_0")?;
    let smooth_code = compile_shader(shaders::SMOOTH, "cs_5_0")?;

    unsafe {
        let mut vs: Option<ID3D11VertexShader> = None;
        device.CreateVertexShader(&vs_code, None, Some(&mut vs))?;
        let mut ps: Option<ID3D11PixelShader> = None;
        device.CreatePixelShader(&ps_code, None, Some(&mut ps))?;
        let mut cs_downsample: Option<ID3D11ComputeShader> = None;
        device.CreateComputeShader(&down_code, None, Some(&mut cs_downsample))?;
        let mut cs_flow: Option<ID3D11ComputeShader> = None;
        device.CreateComputeShader(&flow_code, None, Some(&mut cs_flow))?;
        let mut cs_smooth: Option<ID3D11ComputeShader> = None;
        device.CreateComputeShader(&smooth_code, None, Some(&mut cs_smooth))?;

        Ok(Shaders {
            vs: vs.ok_or("CreateVertexShader вернул null")?,
            ps: ps.ok_or("CreatePixelShader вернул null")?,
            cs_downsample: cs_downsample.ok_or("CreateComputeShader(downsample) вернул null")?,
            cs_flow: cs_flow.ok_or("CreateComputeShader(flow) вернул null")?,
            cs_smooth: cs_smooth.ok_or("CreateComputeShader(smooth) вернул null")?,
        })
    }
}

// ---------------------------------------------------------------------------
// D3D11-ресурсы
// ---------------------------------------------------------------------------

fn create_texture(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    bind_flags: u32,
) -> AnyResult<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind_flags,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut tex))?;
    }
    tex.ok_or_else(|| format!("CreateTexture2D({w}x{h}) вернул null").into())
}

fn create_srv(device: &ID3D11Device, tex: &ID3D11Texture2D) -> AnyResult<ID3D11ShaderResourceView> {
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        device.CreateShaderResourceView(tex, None, Some(&mut srv))?;
    }
    srv.ok_or_else(|| "CreateShaderResourceView вернул null".into())
}

fn create_uav(device: &ID3D11Device, tex: &ID3D11Texture2D) -> AnyResult<ID3D11UnorderedAccessView> {
    let mut uav: Option<ID3D11UnorderedAccessView> = None;
    unsafe {
        device.CreateUnorderedAccessView(tex, None, Some(&mut uav))?;
    }
    uav.ok_or_else(|| "CreateUnorderedAccessView вернул null".into())
}

fn create_rtv(device: &ID3D11Device, tex: &ID3D11Texture2D) -> AnyResult<ID3D11RenderTargetView> {
    let mut rtv: Option<ID3D11RenderTargetView> = None;
    unsafe {
        device.CreateRenderTargetView(tex, None, Some(&mut rtv))?;
    }
    rtv.ok_or_else(|| "CreateRenderTargetView вернул null".into())
}

fn create_dynamic_cb(device: &ID3D11Device, byte_width: u32) -> AnyResult<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_width,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer: Option<ID3D11Buffer> = None;
    unsafe {
        device.CreateBuffer(&desc, None, Some(&mut buffer))?;
    }
    buffer.ok_or_else(|| "CreateBuffer вернул null".into())
}

unsafe fn write_cb<T: Copy>(context: &ID3D11DeviceContext, buffer: &ID3D11Buffer, value: &T) -> AnyResult<()> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
    ptr::copy_nonoverlapping(
        value as *const T as *const u8,
        mapped.pData as *mut u8,
        size_of::<T>(),
    );
    context.Unmap(buffer, 0);
    Ok(())
}

unsafe fn create_sampler(device: &ID3D11Device) -> AnyResult<ID3D11SamplerState> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut sampler: Option<ID3D11SamplerState> = None;
    device.CreateSamplerState(&desc, Some(&mut sampler))?;
    sampler.ok_or_else(|| "CreateSamplerState вернул null".into())
}

unsafe fn create_rasterizer(device: &ID3D11Device) -> AnyResult<ID3D11RasterizerState> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: BOOL(0),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: BOOL(1),
        ScissorEnable: BOOL(0),
        MultisampleEnable: BOOL(0),
        AntialiasedLineEnable: BOOL(0),
    };
    let mut state: Option<ID3D11RasterizerState> = None;
    device.CreateRasterizerState(&desc, Some(&mut state))?;
    state.ok_or_else(|| "CreateRasterizerState вернул null").into()
}

// ---------------------------------------------------------------------------
// GPU-ресурсы кадров и flow
// ---------------------------------------------------------------------------

/// Два полноразмерных реальных кадра (prev/cur) + SRV для рендера.
struct RealTargets {
    tex: [ID3D11Texture2D; 2],
    srv: [ID3D11ShaderResourceView; 2],
    w: u32,
    h: u32,
}

impl RealTargets {
    fn new(device: &ID3D11Device, w: u32, h: u32) -> AnyResult<Self> {
        let bind = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        let t0 = create_texture(device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;
        let t1 = create_texture(device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;
        let s0 = create_srv(device, &t0)?;
        let s1 = create_srv(device, &t1)?;
        Ok(Self {
            tex: [t0, t1],
            srv: [s0, s1],
            w,
            h,
        })
    }
}

/// Ресурсы compute-пайплайна optical flow (даунсэмплированные яркости и два буфера потока).
struct FlowChain {
    fw: u32,
    fh: u32,
    luma_prev_srv: ID3D11ShaderResourceView,
    luma_prev_uav: ID3D11UnorderedAccessView,
    luma_cur_srv: ID3D11ShaderResourceView,
    luma_cur_uav: ID3D11UnorderedAccessView,
    flow_a_srv: ID3D11ShaderResourceView,
    flow_a_uav: ID3D11UnorderedAccessView,
    flow_b_srv: ID3D11ShaderResourceView,
    flow_b_uav: ID3D11UnorderedAccessView,
}

impl FlowChain {
    fn new(device: &ID3D11Device, fw: u32, fh: u32) -> AnyResult<Self> {
        let bind = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32;
        let l0 = create_texture(device, fw, fh, DXGI_FORMAT_R32_FLOAT, bind)?;
        let l1 = create_texture(device, fw, fh, DXGI_FORMAT_R32_FLOAT, bind)?;
        let f0 = create_texture(device, fw, fh, DXGI_FORMAT_R32G32_FLOAT, bind)?;
        let f1 = create_texture(device, fw, fh, DXGI_FORMAT_R32G32_FLOAT, bind)?;
        Ok(Self {
            fw,
            fh,
            luma_prev_srv: create_srv(device, &l0)?,
            luma_prev_uav: create_uav(device, &l0)?,
            luma_cur_srv: create_srv(device, &l1)?,
            luma_cur_uav: create_uav(device, &l1)?,
            flow_a_srv: create_srv(device, &f0)?,
            flow_a_uav: create_uav(device, &f0)?,
            flow_b_srv: create_srv(device, &f1)?,
            flow_b_uav: create_uav(device, &f1)?,
        })
    }
}

unsafe fn css_uav(context: &ID3D11DeviceContext, uavs: &[Option<ID3D11UnorderedAccessView>]) {
    context.CSSetUnorderedAccessViews(0, uavs.len() as u32, Some(uavs.as_ptr()), None);
}

/// Считает optical flow из prev в cur (в пикселях исходного кадра):
///   downsample(prev) -> luma_prev, downsample(cur) -> luma_cur,
///   FLOW(luma_prev, luma_cur) -> flow_a, SMOOTH(flow_a) -> flow_b.
unsafe fn compute_flow(
    context: &ID3D11DeviceContext,
    chain: &FlowChain,
    shaders: &Shaders,
    cb_flow: &ID3D11Buffer,
    prev_srv: &ID3D11ShaderResourceView,
    cur_srv: &ID3D11ShaderResourceView,
    src_w: u32,
    src_h: u32,
) -> AnyResult<()> {
    let cb = FlowCb {
        dst_w: chain.fw,
        dst_h: chain.fh,
        src_w,
        src_h,
        radius: FLOW_RADIUS,
        block: FLOW_BLOCK,
        penalty: FLOW_PENALTY,
        pad: 0.0,
    };
    write_cb(context, cb_flow, &cb)?;

    let gx = (chain.fw + 7) / 8;
    let gy = (chain.fh + 7) / 8;

    context.CSSetConstantBuffers(0, Some(&[Some(cb_flow.clone())]));

    // 1. Яркость предыдущего кадра.
    context.CSSetShader(&shaders.cs_downsample, None);
    context.CSSetShaderResources(0, Some(&[Some(prev_srv.clone())]));
    css_uav(context, &[Some(chain.luma_prev_uav.clone())]);
    context.Dispatch(gx, gy, 1);
    css_uav(context, &[None]);
    context.CSSetShaderResources(0, Some(&[None]));

    // 2. Яркость текущего кадра.
    context.CSSetShaderResources(0, Some(&[Some(cur_srv.clone())]));
    css_uav(context, &[Some(chain.luma_cur_uav.clone())]);
    context.Dispatch(gx, gy, 1);
    css_uav(context, &[None]);
    context.CSSetShaderResources(0, Some(&[None]));

    // 3. Блочный поиск движения (SAD).
    context.CSSetShader(&shaders.cs_flow, None);
    context.CSSetShaderResources(
        0,
        Some(&[
            Some(chain.luma_prev_srv.clone()),
            Some(chain.luma_cur_srv.clone()),
        ]),
    );
    css_uav(context, &[Some(chain.flow_a_uav.clone())]);
    context.Dispatch(gx, gy, 1);
    css_uav(context, &[None]);
    context.CSSetShaderResources(0, Some(&[None, None]));

    // 4. Сглаживание поля потока.
    context.CSSetShader(&shaders.cs_smooth, None);
    context.CSSetShaderResources(0, Some(&[Some(chain.flow_a_srv.clone())]));
    css_uav(context, &[Some(chain.flow_b_uav.clone())]);
    context.Dispatch(gx, gy, 1);
    css_uav(context, &[None]);
    context.CSSetShaderResources(0, Some(&[None]));

    context.CSSetShader(None::<&ID3D11ComputeShader>, None);
    Ok(())
}

/// Полноэкранный треугольник: passthrough (motion == 0) или интерполяция по flow (motion == 1).
#[allow(clippy::too_many_arguments)]
unsafe fn draw_frame(
    context: &ID3D11DeviceContext,
    shaders: &Shaders,
    rtv: &ID3D11RenderTargetView,
    cb_frame: &ID3D11Buffer,
    sampler: &ID3D11SamplerState,
    rasterizer: &ID3D11RasterizerState,
    viewport: &D3D11_VIEWPORT,
    cb: &FrameCb,
    srv_prev: &ID3D11ShaderResourceView,
    srv_cur: &ID3D11ShaderResourceView,
    srv_flow: &ID3D11ShaderResourceView,
) -> AnyResult<()> {
    write_cb(context, cb_frame, cb)?;

    context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None::<&ID3D11DepthStencilView>);
    context.RSSetViewports(Some(slice::from_ref(viewport)));
    context.RSSetState(rasterizer);
    context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context.VSSetShader(&shaders.vs, None);
    context.PSSetShader(&shaders.ps, None);
    context.PSSetConstantBuffers(0, Some(&[Some(cb_frame.clone())]));
    context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
    context.PSSetShaderResources(
        0,
        Some(&[
            Some(srv_prev.clone()),
            Some(srv_cur.clone()),
            Some(srv_flow.clone()),
        ]),
    );
    context.Draw(3, 0);
    // Отвязываем SRV, чтобы в следующем тике можно было безопасно перезаписать текстуры.
    context.PSSetShaderResources(0, Some(&[None, None, None]));
    Ok(())
}

// ---------------------------------------------------------------------------
// Поток рендера
// ---------------------------------------------------------------------------

fn run_render(shared: Arc<Shared>, game_hwnd_raw: isize, cfg: Config) -> AnyResult<()> {
    QUIT_REQUEST.store(false, Ordering::Relaxed);
    let device = &shared.device;
    let context = &shared.context;

    // 1. Монитор, на котором находится окно игры, и геометрия окна вывода.
    let (mon_l, mon_t, mon_w, mon_h) = unsafe {
        let game_hwnd = HWND(game_hwnd_raw as *mut c_void);
        let hmon = MonitorFromWindow(game_hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let r: RECT = mi.rcMonitor;
            (
                r.left,
                r.top,
                (r.right - r.left).max(1),
                (r.bottom - r.top).max(1),
            )
        } else {
            (0, 0, 1280, 720)
        }
    };
    let (out_w, out_h) = cfg.output.unwrap_or((mon_w as u32, mon_h as u32));
    if out_w < 16 || out_h < 16 || out_w > 16384 || out_h > 16384 {
        return Err(format!("Некорректный размер вывода {out_w}x{out_h}").into());
    }
    let (win_x, win_y) = if cfg.output.is_some() {
        (
            mon_l + (mon_w - out_w as i32) / 2,
            mon_t + (mon_h - out_h as i32) / 2,
        )
    } else {
        (mon_l, mon_t)
    };

    // 2. Окно-оверлей.
    let hmodule = unsafe { GetModuleHandleW(None)? };
    let hinstance = HINSTANCE(hmodule.0);
    let class_name = w!("VegaFrameOverlayWnd");
    let hwnd = unsafe {
        create_overlay_window(
            hinstance,
            class_name,
            win_x,
            win_y,
            out_w as i32,
            out_h as i32,
        )?
    };

    // 3. Горячие клавиши.
    unsafe {
        if let Err(e) = RegisterHotKey(
            Some(hwnd),
            HOTKEY_QUIT,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_Q,
        ) {
            eprintln!("[vega-frame] не удалось зарегистрировать Ctrl+Alt+Q: {e}");
        }
        if let Err(e) = RegisterHotKey(
            Some(hwnd),
            HOTKEY_TOGGLE,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_H,
        ) {
            eprintln!("[vega-frame] не удалось зарегистрировать Ctrl+Alt+H: {e}");
        }
    }

    // 4. Swapchain: сначала layered+click-through, при ошибке — обычное окно.
    let swapchain = match unsafe { make_swapchain(device, hwnd, out_w, out_h) } {
        Ok(sc) => {
            println!(
                "[vega-frame] вывод {}x{}: swapchain создан, click-through включён",
                out_w, out_h
            );
            sc
        }
        Err(first_err) => {
            eprintln!(
                "[vega-frame] layered+flip swapchain недоступен ({first_err}); fallback без click-through"
            );
            eprintln!(
                "[vega-frame] если мышь не доходит до игры — Ctrl+Alt+H скрывает/показывает оверлей"
            );
            unsafe { strip_layered_style(hwnd) };
            let sc = unsafe { make_swapchain(device, hwnd, out_w, out_h)? };
            println!(
                "[vega-frame] вывод {}x{}: swapchain создан (без click-through)",
                out_w, out_h
            );
            sc
        }
    };
    unsafe {
        if let Ok(dxgi_dev) = device.cast::<IDXGIDevice1>() {
            let _ = dxgi_dev.SetMaximumFrameLatency(1);
        }
    }

    // 5. Ресурсы рендера.
    let back_buffer: ID3D11Texture2D = unsafe { swapchain.GetBuffer(0)? };
    let rtv = create_rtv(device, &back_buffer)?;
    let shaders = compile_shaders(device)?;
    let cb_frame = create_dynamic_cb(device, size_of::<FrameCb>() as u32)?;
    let cb_flow = create_dynamic_cb(device, size_of::<FlowCb>() as u32)?;
    let sampler = unsafe { create_sampler(device)? };
    let rasterizer = unsafe { create_rasterizer(device)? };
    let viewport = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: out_w as f32,
        Height: out_h as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };

    let mut real: Option<RealTargets> = None;
    let mut flow: Option<FlowChain> = None;
    let mut last_seq: u64 = 0;
    let mut cur_i: usize = 0;
    let mut prev_i: usize = 1;
    let mut have_any = false;
    let mut have_prev = false;
    let mut pending_real = false;
    let mut flow_dirty = true;
    let mut gen_active = false;
    let mut gap_score: u32 = 0;
    let mut last_new_time = Instant::now();

    enum PresentKind {
        Real(usize),
        Blend,
    }

    loop {
        // Сообщения потока рендера (горячие клавиши, закрытие окна).
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if shared.quit.load(Ordering::Relaxed) || QUIT_REQUEST.load(Ordering::Relaxed) {
            break;
        }

        // Забираем самый свежий кадр из слота захвата, если он обновился.
        let mut incoming: Option<(u64, ID3D11Texture2D, u32, u32)> = None;
        {
            let slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.seq != last_seq {
                if let Some(tex) = &slot.texture {
                    incoming = Some((slot.seq, tex.clone(), slot.width, slot.height));
                }
            }
        }

        let mut had_new = false;
        let mut prev_unshown = false;
        if let Some((seq, slot_tex, w, h)) = incoming {
            last_seq = seq;
            if w == 0 || h == 0 {
                continue;
            }
            had_new = true;

            let need_recreate = real.as_ref().map_or(true, |r| r.w != w || r.h != h);
            if need_recreate {
                let r = RealTargets::new(device, w, h)?;
                let fw = (w + FLOW_BLOCK - 1) / FLOW_BLOCK;
                let fh = (h + FLOW_BLOCK - 1) / FLOW_BLOCK;
                let f = FlowChain::new(device, fw, fh)?;
                real = Some(r);
                flow = Some(f);
                have_any = false;
                have_prev = false;
                pending_real = false;
                gen_active = false;
                gap_score = 0;
                flow_dirty = true;
                cur_i = 0;
                prev_i = 1;
                println!("[vega-frame] поток {}x{} (flow {}x{})", w, h, fw, fh);
            }

            // Старый cur становится prev, новый кадр пишем в освободившийся слот.
            prev_unshown = pending_real;
            if have_any {
                std::mem::swap(&mut cur_i, &mut prev_i);
                have_prev = true;
            } else {
                have_any = true;
                have_prev = false;
                cur_i = 0;
                prev_i = 1;
            }
            let r = real.as_ref().unwrap();
            unsafe {
                context.CopyResource(&r.tex[cur_i], &slot_tex);
            }
            pending_real = true;
            flow_dirty = true;
            last_new_time = Instant::now();
        }

        if !have_any {
            thread::sleep(Duration::from_millis(1));
            continue;
        }

        // Адаптивное включение генерации: только если источник заметно медленнее дисплея.
        if had_new {
            gap_score = gap_score.saturating_sub(1);
        } else {
            gap_score = (gap_score + 2).min(16);
        }
        if cfg.fg {
            if !had_new && gap_score >= 4 && have_prev {
                gen_active = true;
            }
            if gen_active && gap_score <= 1 {
                gen_active = false;
                pending_real = false;
            }
        } else {
            gen_active = false;
            pending_real = false;
        }

        // Долго нет новых кадров (статичная сцена/пауза) — только реальный кадр, без flow.
        let stale = !had_new && last_new_time.elapsed() > Duration::from_millis(250);
        if stale {
            gen_active = false;
            pending_real = false;
        }

        let kind = if had_new {
            if cfg.fg && gen_active && have_prev {
                if prev_unshown {
                    // Держим задержку в один тик: показываем предыдущий реальный кадр,
                    // новый остаётся в очереди на следующий тик.
                    pending_real = true;
                    PresentKind::Real(prev_i)
                } else {
                    let r = real.as_ref().unwrap();
                    let f = flow.as_ref().unwrap();
                    if flow_dirty {
                        compute_flow(
                            context,
                            f,
                            &shaders,
                            &cb_flow,
                            &r.srv[prev_i],
                            &r.srv[cur_i],
                            r.w,
                            r.h,
                        )?;
                        flow_dirty = false;
                    }
                    pending_real = true;
                    PresentKind::Blend
                }
            } else {
                pending_real = false;
                PresentKind::Real(cur_i)
            }
        } else {
            // Тик без нового кадра: показываем реальный последний кадр.
            pending_real = false;
            PresentKind::Real(cur_i)
        };

        let r = real.as_ref().unwrap();
        let f = flow.as_ref().unwrap();
        let (srv_prev, srv_cur, motion, blend_t) = match kind {
            PresentKind::Real(i) => (r.srv[i].clone(), r.srv[i].clone(), 0.0f32, 0.0f32),
            PresentKind::Blend => (
                r.srv[prev_i].clone(),
                r.srv[cur_i].clone(),
                1.0f32,
                0.5f32,
            ),
        };
        let cb = FrameCb {
            texel_x: 1.0 / r.w as f32,
            texel_y: 1.0 / r.h as f32,
            blend_t,
            motion,
            frame_w: r.w as f32,
            frame_h: r.h as f32,
            pad0: 0.0,
            pad1: 0.0,
        };
        unsafe {
            draw_frame(
                context,
                &shaders,
                &rtv,
                &cb_frame,
                &sampler,
                &rasterizer,
                &viewport,
                &cb,
                &srv_prev,
                &srv_cur,
                &f.flow_b_srv,
            )?;
        }

        let hr = unsafe { swapchain.Present(1, DXGI_PRESENT(0)) };
        if let Err(e) = hr.ok() {
            return Err(format!("IDXGISwapChain::Present: {e}").into());
        }
    }

    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_QUIT);
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_TOGGLE);
        let _ = DestroyWindow(hwnd);
    }
    println!("[vega-frame] остановлено пользователем");
    Ok(())
}
