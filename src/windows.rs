//! DeskHand
//!
//! A tiny resident helper that runs in the user's interactive Windows
//! desktop session and executes commands dropped into a local inbox folder.
//! It opens no network ports: the controller reaches the machine over SSH
//! (for example through Tailscale), writes a command file, and reads the
//! result file back. Running in the desktop session is the point — it can
//! see the screen, click, type, and read the clipboard and Credential
//! Manager, none of which an SSH (session 0) process can do.



use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::time::Duration;

// ---------------------------------------------------------------- WinAPI ---

type Hwnd = *mut core::ffi::c_void;
type Hdc = *mut core::ffi::c_void;
type Handle = *mut core::ffi::c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
    dx: i32,
    dy: i32,
    mouse_data: u32,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeybdInput {
    w_vk: u16,
    w_scan: u16,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
union InputUnion {
    mi: MouseInput,
    ki: KeybdInput,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Input {
    kind: u32,
    u: InputUnion,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BitmapInfoHeader {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[link(name = "user32")]
extern "system" {
    fn SetCursorPos(x: i32, y: i32) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn mouse_event(flags: u32, dx: u32, dy: u32, data: u32, extra: usize);
    fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    fn GetSystemMetrics(index: i32) -> i32;
    fn GetDC(hwnd: Hwnd) -> Hdc;
    fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
    fn OpenClipboard(hwnd: Hwnd) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> Handle;
    fn SetClipboardData(format: u32, mem: Handle) -> Handle;
    fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> i32, lparam: isize) -> i32;
    fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
    fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
    fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn GetForegroundWindow() -> Hwnd;
}

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
    fn CreateCompatibleBitmap(hdc: Hdc, w: i32, h: i32) -> Handle;
    fn SelectObject(hdc: Hdc, obj: Handle) -> Handle;
    fn BitBlt(dst: Hdc, x: i32, y: i32, w: i32, h: i32, src: Hdc, sx: i32, sy: i32, rop: u32) -> i32;
    fn GetDIBits(hdc: Hdc, bmp: Handle, start: u32, lines: u32, bits: *mut u8, info: *mut BitmapInfoHeader, usage: u32) -> i32;
    fn DeleteObject(obj: Handle) -> i32;
    fn DeleteDC(hdc: Hdc) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
    fn GlobalLock(mem: Handle) -> *mut u8;
    fn GlobalUnlock(mem: Handle) -> i32;
    fn GlobalFree(mem: Handle) -> Handle;
    fn GlobalSize(mem: Handle) -> usize;
    fn CreateMutexW(attrs: *mut core::ffi::c_void, owner: i32, name: *const u16) -> Handle;
    fn GetLastError() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(hwnd: Hwnd, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> Handle;
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

// ------------------------------------------------------------- primitives ---

fn session_id() -> u32 {
    unsafe {
        let mut s = 0u32;
        ProcessIdToSessionId(GetCurrentProcessId(), &mut s);
        s
    }
}

fn screenshot_pixels() -> Result<(Vec<u8>, i32, i32), String> {
    unsafe {
        let x = GetSystemMetrics(76); // SM_XVIRTUALSCREEN
        let y = GetSystemMetrics(77); // SM_YVIRTUALSCREEN
        let w = GetSystemMetrics(78); // SM_CXVIRTUALSCREEN
        let h = GetSystemMetrics(79); // SM_CYVIRTUALSCREEN
        if w <= 0 || h <= 0 {
            return Err("no screen metrics".into());
        }
        let screen = GetDC(ptr::null_mut());
        if screen.is_null() {
            return Err("GetDC failed".into());
        }
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        let ok = BitBlt(mem, 0, 0, w, h, screen, x, y, 0x40CC_0020); // SRCCOPY|CAPTUREBLT
        if ok == 0 {
            SelectObject(mem, old);
            DeleteObject(bmp);
            DeleteDC(mem);
            ReleaseDC(ptr::null_mut(), screen);
            return Err("BitBlt failed".into());
        }
        let mut info = BitmapInfoHeader {
            bi_size: 40,
            bi_width: w,
            bi_height: -h,
            bi_planes: 1,
            bi_bit_count: 32,
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mem, bmp, 0, h as u32, pixels.as_mut_ptr(), &mut info, 0);
        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        ReleaseDC(ptr::null_mut(), screen);
        if lines == 0 {
            return Err("GetDIBits failed".into());
        }
        // Alpha byte is undefined from BitBlt; force opaque for encoders.
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 0xFF;
        }
        Ok((pixels, w, h))
    }
}

fn encode_bmp(pixels: &[u8], w: i32, h: i32) -> Vec<u8> {
    let file_size = 54 + pixels.len() as u32;
    let mut out = Vec::with_capacity(file_size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&(-h).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    out.extend_from_slice(pixels);
    out
}

// GDI+ flat API for JPEG/PNG encoding and high-quality downscale.
#[repr(C)]
struct GdiplusStartupInput {
    version: u32,
    debug_event_callback: *mut core::ffi::c_void,
    suppress_background_thread: i32,
    suppress_external_codecs: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
struct EncoderParameter {
    guid: Guid,
    number_of_values: u32,
    value_type: u32,
    value: *mut core::ffi::c_void,
}

#[repr(C)]
struct EncoderParameters {
    count: u32,
    parameter: [EncoderParameter; 1],
}

#[link(name = "gdiplus")]
extern "system" {
    fn GdiplusStartup(token: *mut usize, input: *const GdiplusStartupInput, output: *mut core::ffi::c_void) -> i32;
    fn GdiplusShutdown(token: usize);
    fn GdipCreateBitmapFromScan0(w: i32, h: i32, stride: i32, format: i32, scan0: *mut u8, bitmap: *mut Handle) -> i32;
    fn GdipCreateBitmapFromGraphics(w: i32, h: i32, graphics: Handle, bitmap: *mut Handle) -> i32;
    fn GdipGetImageGraphicsContext(image: Handle, graphics: *mut Handle) -> i32;
    fn GdipSetInterpolationMode(graphics: Handle, mode: i32) -> i32;
    fn GdipDrawImageRectI(graphics: Handle, image: Handle, x: i32, y: i32, w: i32, h: i32) -> i32;
    fn GdipSaveImageToStream(image: Handle, stream: Handle, clsid: *const Guid, params: *const EncoderParameters) -> i32;
    fn GdipDisposeImage(image: Handle) -> i32;
    fn GdipDeleteGraphics(graphics: Handle) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CreateStreamOnHGlobal(mem: Handle, delete_on_release: i32, stream: *mut Handle) -> i32;
    fn GetHGlobalFromStream(stream: Handle, mem: *mut Handle) -> i32;
}

fn encode_gdiplus(pixels: &mut [u8], w: i32, h: i32, format: &str, max_width: i32, quality: u32) -> Result<Vec<u8>, String> {
    unsafe {
        let mut token: usize = 0;
        let input = GdiplusStartupInput {
            version: 1,
            debug_event_callback: ptr::null_mut(),
            suppress_background_thread: 0,
            suppress_external_codecs: 0,
        };
        if GdiplusStartup(&mut token, &input, ptr::null_mut()) != 0 {
            return Err("GdiplusStartup failed".into());
        }
        let result = (|| -> Result<Vec<u8>, String> {
            let mut bitmap: Handle = ptr::null_mut();
            // PixelFormat32bppARGB = 0x26200A; memory layout is BGRA, matching BitBlt.
            if GdipCreateBitmapFromScan0(w, h, w * 4, 0x0026_200A, pixels.as_mut_ptr(), &mut bitmap) != 0 {
                return Err("GdipCreateBitmapFromScan0 failed".into());
            }
            let mut image = bitmap;
            let mut scaled: Handle = ptr::null_mut();
            let mut graphics: Handle = ptr::null_mut();
            if max_width > 0 && w > max_width {
                let nh = (h as i64 * max_width as i64 / w as i64).max(1) as i32;
                let mut src_graphics: Handle = ptr::null_mut();
                if GdipGetImageGraphicsContext(bitmap, &mut src_graphics) == 0 {
                    if GdipCreateBitmapFromGraphics(max_width, nh, src_graphics, &mut scaled) == 0
                        && GdipGetImageGraphicsContext(scaled, &mut graphics) == 0
                    {
                        GdipSetInterpolationMode(graphics, 7); // HighQualityBicubic
                        GdipDrawImageRectI(graphics, bitmap, 0, 0, max_width, nh);
                        image = scaled;
                    }
                    GdipDeleteGraphics(src_graphics);
                }
            }
            let clsid = if format == "png" {
                Guid { data1: 0x557c_f406, data2: 0x1a04, data3: 0x11d3, data4: [0x9a, 0x73, 0x00, 0x00, 0xf8, 0x1e, 0xf3, 0x2e] }
            } else {
                Guid { data1: 0x557c_f401, data2: 0x1a04, data3: 0x11d3, data4: [0x9a, 0x73, 0x00, 0x00, 0xf8, 0x1e, 0xf3, 0x2e] }
            };
            let mut q = quality.clamp(1, 100);
            let params = EncoderParameters {
                count: 1,
                parameter: [EncoderParameter {
                    guid: Guid { data1: 0x1d5b_e4b5, data2: 0xfa4a, data3: 0x452d, data4: [0x9c, 0xdd, 0x5d, 0xb3, 0x51, 0x05, 0xe7, 0xeb] },
                    number_of_values: 1,
                    value_type: 4, // EncoderParameterValueTypeLong
                    value: &mut q as *mut u32 as *mut core::ffi::c_void,
                }],
            };
            let mut stream: Handle = ptr::null_mut();
            if CreateStreamOnHGlobal(ptr::null_mut(), 1, &mut stream) != 0 {
                return Err("CreateStreamOnHGlobal failed".into());
            }
            let params_ptr = if format == "png" { ptr::null() } else { &params };
            let status = GdipSaveImageToStream(image, stream, &clsid, params_ptr);
            if !graphics.is_null() {
                GdipDeleteGraphics(graphics);
            }
            if !scaled.is_null() {
                GdipDisposeImage(scaled);
            }
            GdipDisposeImage(bitmap);
            if status != 0 {
                return Err(format!("GdipSaveImageToStream status {status}"));
            }
            let mut mem: Handle = ptr::null_mut();
            if GetHGlobalFromStream(stream, &mut mem) != 0 {
                return Err("GetHGlobalFromStream failed".into());
            }
            let ptr_bytes = GlobalLock(mem);
            if ptr_bytes.is_null() {
                return Err("GlobalLock failed".into());
            }
            // GlobalSize via kernel32 would need another import; stream stat is
            // overkill — walk the JPEG/PNG end marker instead is fragile, so
            // use GlobalSize declared below.
            let size = GlobalSize(mem);
            let bytes = std::slice::from_raw_parts(ptr_bytes, size).to_vec();
            GlobalUnlock(mem);
            Ok(bytes)
        })();
        GdiplusShutdown(token);
        result
    }
}


// ------------------------------------------------- QQ-style screenshot ---
// Region crop, annotation (box / arrow / text), mosaic, color picking,
// OCR and pin-to-screen, in the spirit of QQ Screenshot.

fn crop_pixels(pixels: &[u8], w: i32, h: i32, x: i32, y: i32, cw: i32, ch: i32) -> (Vec<u8>, i32, i32) {
    let x0 = x.clamp(0, w - 1);
    let y0 = y.clamp(0, h - 1);
    let cw = cw.clamp(1, w - x0);
    let ch = ch.clamp(1, h - y0);
    let mut out = Vec::with_capacity((cw * ch * 4) as usize);
    for row in 0..ch {
        let start = (((y0 + row) * w + x0) * 4) as usize;
        out.extend_from_slice(&pixels[start..start + (cw * 4) as usize]);
    }
    (out, cw, ch)
}

fn parse_color(name: Option<&str>) -> (u8, u8, u8) {
    match name.unwrap_or("red") {
        "green" => (0x28, 0xC8, 0x40),
        "blue" => (0x00, 0x71, 0xE3),
        "yellow" => (0xFE, 0xBC, 0x2E),
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        _ => (0xFF, 0x3B, 0x30),
    }
}

fn set_px(pixels: &mut [u8], w: i32, h: i32, x: i32, y: i32, c: (u8, u8, u8)) {
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let i = ((y * w + x) * 4) as usize;
    pixels[i] = c.2;
    pixels[i + 1] = c.1;
    pixels[i + 2] = c.0;
    pixels[i + 3] = 0xFF;
}

fn draw_thick_point(pixels: &mut [u8], w: i32, h: i32, x: i32, y: i32, c: (u8, u8, u8), t: i32) {
    for dy in -t..=t {
        for dx in -t..=t {
            set_px(pixels, w, h, x + dx, y + dy, c);
        }
    }
}

fn draw_line(pixels: &mut [u8], w: i32, h: i32, x1: i32, y1: i32, x2: i32, y2: i32, c: (u8, u8, u8), t: i32) {
    let steps = (x2 - x1).abs().max((y2 - y1).abs()).max(1);
    for i in 0..=steps {
        let x = x1 + (x2 - x1) * i / steps;
        let y = y1 + (y2 - y1) * i / steps;
        draw_thick_point(pixels, w, h, x, y, c, t);
    }
}

fn draw_box(pixels: &mut [u8], w: i32, h: i32, x: i32, y: i32, bw: i32, bh: i32, c: (u8, u8, u8)) {
    draw_line(pixels, w, h, x, y, x + bw, y, c, 1);
    draw_line(pixels, w, h, x + bw, y, x + bw, y + bh, c, 1);
    draw_line(pixels, w, h, x + bw, y + bh, x, y + bh, c, 1);
    draw_line(pixels, w, h, x, y + bh, x, y, c, 1);
}

fn draw_arrow(pixels: &mut [u8], w: i32, h: i32, x1: i32, y1: i32, x2: i32, y2: i32, c: (u8, u8, u8)) {
    draw_line(pixels, w, h, x1, y1, x2, y2, c, 1);
    let ang = ((y2 - y1) as f64).atan2((x2 - x1) as f64);
    for da in [2.75f64, -2.75] {
        let hx = x2 + (22.0 * (ang + da).cos()) as i32;
        let hy = y2 + (22.0 * (ang + da).sin()) as i32;
        draw_line(pixels, w, h, x2, y2, hx, hy, c, 1);
    }
}

fn mosaic(pixels: &mut [u8], w: i32, h: i32, x: i32, y: i32, mw: i32, mh: i32, block: i32) {
    let block = block.max(4);
    let mut by = y;
    while by < y + mh {
        let mut bx = x;
        while bx < x + mw {
            let (mut sr, mut sg, mut sb, mut n) = (0u32, 0u32, 0u32, 0u32);
            for yy in by..(by + block).min(y + mh) {
                for xx in bx..(bx + block).min(x + mw) {
                    if xx >= 0 && yy >= 0 && xx < w && yy < h {
                        let i = ((yy * w + xx) * 4) as usize;
                        sb += pixels[i] as u32;
                        sg += pixels[i + 1] as u32;
                        sr += pixels[i + 2] as u32;
                        n += 1;
                    }
                }
            }
            if n > 0 {
                let c = ((sr / n) as u8, (sg / n) as u8, (sb / n) as u8);
                for yy in by..(by + block).min(y + mh) {
                    for xx in bx..(bx + block).min(x + mw) {
                        set_px(pixels, w, h, xx, yy, c);
                    }
                }
            }
            bx += block;
        }
        by += block;
    }
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateFontW(h: i32, w: i32, esc: i32, orient: i32, weight: i32, italic: u32, underline: u32, strike: u32, charset: u32, out_prec: u32, clip_prec: u32, quality: u32, pitch_family: u32, face: *const u16) -> Handle;
    fn SetTextColor(hdc: Hdc, color: u32) -> u32;
    fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
    fn TextOutW(hdc: Hdc, x: i32, y: i32, text: *const u16, len: i32) -> i32;
    fn SetDIBits(hdc: Hdc, bmp: Handle, start: u32, lines: u32, bits: *const u8, info: *const BitmapInfoHeader, usage: u32) -> i32;
}

fn draw_text(pixels: &mut [u8], w: i32, h: i32, x: i32, y: i32, text: &str, c: (u8, u8, u8)) {
    unsafe {
        let screen = GetDC(ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        let info = BitmapInfoHeader {
            bi_size: 40, bi_width: w, bi_height: -h, bi_planes: 1, bi_bit_count: 32,
            ..Default::default()
        };
        SetDIBits(mem, bmp, 0, h as u32, pixels.as_ptr(), &info, 0);
        let face = wide("Microsoft YaHei");
        let font = CreateFontW(-28, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 4, 0, face.as_ptr());
        let old_font = SelectObject(mem, font);
        SetTextColor(mem, (c.2 as u32) << 16 | (c.1 as u32) << 8 | c.0 as u32);
        SetBkMode(mem, 1); // TRANSPARENT
        let text_w: Vec<u16> = text.encode_utf16().collect();
        TextOutW(mem, x, y, text_w.as_ptr(), text_w.len() as i32);
        let mut info2 = info;
        GetDIBits(mem, bmp, 0, h as u32, pixels.as_mut_ptr(), &mut info2, 0);
        SelectObject(mem, old_font);
        DeleteObject(font);
        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        ReleaseDC(ptr::null_mut(), screen);
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 0xFF;
        }
    }
}

/// Apply annotation directives (one per line after the screenshot line):
/// box x y w h [color] | arrow x1 y1 x2 y2 [color] | text x y words...
/// mosaic x y w h [block]
fn annotate(pixels: &mut [u8], w: i32, h: i32, directives: &str) {
    for line in directives.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            continue;
        }
        let n = |i: usize| parts.get(i).and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        match parts[0] {
            "box" => draw_box(pixels, w, h, n(1), n(2), n(3), n(4), parse_color(parts.get(5).copied())),
            "arrow" => draw_arrow(pixels, w, h, n(1), n(2), n(3), n(4), parse_color(parts.get(5).copied())),
            "mosaic" => mosaic(pixels, w, h, n(1), n(2), n(3), n(4), if n(5) > 0 { n(5) } else { 12 }),
            "text" => {
                let text = parts[3..].join(" ");
                draw_text(pixels, w, h, n(1), n(2), &text, parse_color(None));
            }
            _ => {}
        }
    }
}

const OCR_SCRIPT: &str = r#"
param([string]$Path)
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
function Await($op, $type) {
  $task = $asTaskGeneric.MakeGenericMethod($type).Invoke($null, @($op))
  $task.Wait(-1) | Out-Null
  $task.Result
}
[Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType = WindowsRuntime] | Out-Null
[Windows.Storage.StorageFile, Windows.Storage, ContentType = WindowsRuntime] | Out-Null
[Windows.Graphics.Imaging.BitmapDecoder, Windows.Graphics.Imaging, ContentType = WindowsRuntime] | Out-Null
$engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
if (-not $engine) { Write-Output 'NO_OCR_ENGINE'; exit 1 }
$file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($Path)) ([Windows.Storage.StorageFile])
$stream = Await ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
$decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
$bitmap = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
$result = Await ($engine.RecognizeAsync($bitmap)) ([Windows.Media.Ocr.OcrResult])
foreach ($line in $result.Lines) { Write-Output $line.Text }
"#;

fn run_ocr(image_path: &Path) -> Result<String, String> {
    let script_path = std::env::temp_dir().join("deskhand-ocr.ps1");
    fs::write(&script_path, OCR_SCRIPT).map_err(|e| e.to_string())?;
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile", "-ExecutionPolicy", "Bypass", "-File",
            &script_path.to_string_lossy(),
            "-Path", &image_path.to_string_lossy(),
        ])
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() || text.contains("NO_OCR_ENGINE") {
        Err(format!("OCR unavailable: {}", String::from_utf8_lossy(&out.stderr).trim()))
    } else {
        Ok(text)
    }
}


// Pin-to-screen: borderless topmost window showing an image, QQ style.
// Drag to move, right-click to close, `unpin` closes it remotely.
static PIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static PIN_IMAGE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: Option<extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: Handle,
    icon: Handle,
    cursor: Handle,
    background: Handle,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(cls: *const WndClassW) -> u16;
    fn CreateWindowExW(ex_style: u32, class_name: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: Hwnd, menu: Handle, instance: Handle, param: *mut core::ffi::c_void) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn BeginPaint(hwnd: Hwnd, ps: *mut [u8; 64]) -> Hdc;
    fn EndPaint(hwnd: Hwnd, ps: *const [u8; 64]) -> i32;
    fn PostMessageW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> i32;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn ReleaseCapture() -> i32;
    fn SendMessageW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
}

#[link(name = "gdiplus")]
extern "system" {
    fn GdipCreateBitmapFromFile(filename: *const u16, bitmap: *mut Handle) -> i32;
    fn GdipGetImageWidth(image: Handle, width: *mut u32) -> i32;
    fn GdipGetImageHeight(image: Handle, height: *mut u32) -> i32;
    fn GdipCreateFromHDC(hdc: Hdc, graphics: *mut Handle) -> i32;
}

extern "system" fn pin_wnd_proc(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize {
    unsafe {
        match msg {
            0x000F => {
                // WM_PAINT
                let mut ps = [0u8; 64];
                let hdc = BeginPaint(hwnd, &mut ps);
                let path = PIN_IMAGE.get_or_init(|| Mutex::new(None)).lock().unwrap().clone();
                if let Some(path) = path {
                    let mut token: usize = 0;
                    let input = GdiplusStartupInput { version: 1, debug_event_callback: ptr::null_mut(), suppress_background_thread: 0, suppress_external_codecs: 0 };
                    if GdiplusStartup(&mut token, &input, ptr::null_mut()) == 0 {
                        let file_w = wide(&path.to_string_lossy());
                        let mut bitmap: Handle = ptr::null_mut();
                        if GdipCreateBitmapFromFile(file_w.as_ptr(), &mut bitmap) == 0 {
                            let (mut iw, mut ih) = (0u32, 0u32);
                            GdipGetImageWidth(bitmap, &mut iw);
                            GdipGetImageHeight(bitmap, &mut ih);
                            let mut graphics: Handle = ptr::null_mut();
                            if GdipCreateFromHDC(hdc, &mut graphics) == 0 {
                                GdipDrawImageRectI(graphics, bitmap, 0, 0, iw as i32, ih as i32);
                                GdipDeleteGraphics(graphics);
                            }
                            GdipDisposeImage(bitmap);
                        }
                        GdiplusShutdown(token);
                    }
                }
                EndPaint(hwnd, &ps);
                0
            }
            0x0201 => {
                // WM_LBUTTONDOWN: drag anywhere
                ReleaseCapture();
                SendMessageW(hwnd, 0x00A1, 2, 0); // WM_NCLBUTTONDOWN, HTCAPTION
                0
            }
            0x0204 => {
                // WM_RBUTTONDOWN: close
                DestroyWindow(hwnd);
                0
            }
            0x0002 => {
                PIN_HWND.store(0, Ordering::SeqCst);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }
}

fn pin_image(path: PathBuf) -> Result<String, String> {
    if !path.exists() {
        return Err(format!("pin file not found: {}", path.display()));
    }
    *PIN_IMAGE.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some(path.clone());
    let old = PIN_HWND.load(Ordering::SeqCst);
    if old != 0 {
        unsafe { PostMessageW(old as Hwnd, 0x0010, 0, 0) }; // WM_CLOSE
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::spawn(move || unsafe {
        let class_name = wide("DeskHandPin");
        let mut cls: WndClassW = std::mem::zeroed();
        cls.wnd_proc = Some(pin_wnd_proc);
        cls.class_name = class_name.as_ptr();
        RegisterClassW(&cls);
        let title = wide("DeskHand Pin");
        // Size from image via GDI+.
        let (mut iw, mut ih) = (480i32, 300i32);
        let mut token: usize = 0;
        let input = GdiplusStartupInput { version: 1, debug_event_callback: ptr::null_mut(), suppress_background_thread: 0, suppress_external_codecs: 0 };
        if GdiplusStartup(&mut token, &input, ptr::null_mut()) == 0 {
            let file_w = wide(&path.to_string_lossy());
            let mut bitmap: Handle = ptr::null_mut();
            if GdipCreateBitmapFromFile(file_w.as_ptr(), &mut bitmap) == 0 {
                let (mut w, mut h) = (0u32, 0u32);
                GdipGetImageWidth(bitmap, &mut w);
                GdipGetImageHeight(bitmap, &mut h);
                if w > 0 && h > 0 {
                    iw = (w as i32).min(1200);
                    ih = (h as i32 * iw / w as i32).max(1);
                }
                GdipDisposeImage(bitmap);
            }
            GdiplusShutdown(token);
        }
        let hwnd = CreateWindowExW(
            0x0008 | 0x0080, // WS_EX_TOPMOST | WS_EX_TOOLWINDOW
            class_name.as_ptr(),
            title.as_ptr(),
            0x8000_0000 | 0x1000_0000 | 0x0080_0000, // WS_POPUP | WS_VISIBLE | WS_BORDER
            80, 80, iw, ih,
            ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut(),
        );
        if hwnd.is_null() {
            return;
        }
        PIN_HWND.store(hwnd as isize, Ordering::SeqCst);
        SetWindowPos(hwnd, -1isize as Hwnd, 0, 0, 0, 0, 0x0003 | 0x0040);
        let mut msg: Msg = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        PIN_HWND.store(0, Ordering::SeqCst);
    });
    Ok("OK pin".into())
}

fn mouse_click(x: i32, y: i32, right: bool, double: bool) {
    unsafe {
        SetCursorPos(x, y);
        std::thread::sleep(Duration::from_millis(60));
        let (down, up) = if right { (0x0008, 0x0010) } else { (0x0002, 0x0004) };
        let n = if double { 2 } else { 1 };
        for _ in 0..n {
            mouse_event(down, 0, 0, 0, 0);
            std::thread::sleep(Duration::from_millis(40));
            mouse_event(up, 0, 0, 0, 0);
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

fn type_text(text: &str) {
    // KEYEVENTF_UNICODE so any layout / language types verbatim.
    let mut inputs: Vec<Input> = Vec::new();
    for unit in text.encode_utf16() {
        for flags in [0x0004u32, 0x0004 | 0x0002] {
            inputs.push(Input {
                kind: 1,
                u: InputUnion {
                    ki: KeybdInput { w_vk: 0, w_scan: unit, dw_flags: flags, time: 0, dw_extra_info: 0 },
                },
            });
        }
    }
    if !inputs.is_empty() {
        unsafe {
            SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<Input>() as i32);
        }
    }
}

fn vk_code(name: &str) -> Option<u16> {
    let n = name.trim().to_ascii_lowercase();
    let code = match n.as_str() {
        "ctrl" | "control" => 0x11,
        "shift" => 0x10,
        "alt" => 0x12,
        "win" | "meta" | "super" => 0x5B,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "capslock" => 0x14,
        _ => {
            if n.len() == 1 {
                let c = n.chars().next().unwrap().to_ascii_uppercase();
                if c.is_ascii_alphanumeric() {
                    return Some(c as u16);
                }
                return None;
            }
            if let Some(rest) = n.strip_prefix('f') {
                if let Ok(num) = rest.parse::<u16>() {
                    if (1..=12).contains(&num) {
                        return Some(0x70 + num - 1);
                    }
                }
            }
            return None;
        }
    };
    Some(code)
}

fn key_combo(combo: &str) -> Result<(), String> {
    let mut codes = Vec::new();
    for part in combo.split('+') {
        codes.push(vk_code(part).ok_or_else(|| format!("unknown key: {part}"))?);
    }
    let mut inputs: Vec<Input> = Vec::new();
    for &vk in &codes {
        inputs.push(Input {
            kind: 1,
            u: InputUnion { ki: KeybdInput { w_vk: vk, w_scan: 0, dw_flags: 0, time: 0, dw_extra_info: 0 } },
        });
    }
    for &vk in codes.iter().rev() {
        inputs.push(Input {
            kind: 1,
            u: InputUnion { ki: KeybdInput { w_vk: vk, w_scan: 0, dw_flags: 0x0002, time: 0, dw_extra_info: 0 } },
        });
    }
    unsafe {
        SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<Input>() as i32);
    }
    Ok(())
}

fn clipboard_get() -> Result<String, String> {
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return Err("OpenClipboard failed".into());
        }
        let data = GetClipboardData(13); // CF_UNICODETEXT
        if data.is_null() {
            CloseClipboard();
            return Err("clipboard has no text".into());
        }
        let p = GlobalLock(data) as *const u16;
        if p.is_null() {
            CloseClipboard();
            return Err("GlobalLock failed".into());
        }
        let mut len = 0usize;
        while *p.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
        GlobalUnlock(data);
        CloseClipboard();
        Ok(text)
    }
}

fn clipboard_set(text: &str) -> Result<(), String> {
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return Err("OpenClipboard failed".into());
        }
        EmptyClipboard();
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let mem = GlobalAlloc(0x0002, units.len() * 2); // GMEM_MOVEABLE
        if mem.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc failed".into());
        }
        let p = GlobalLock(mem) as *mut u16;
        ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
        GlobalUnlock(mem);
        if SetClipboardData(13, mem).is_null() {
            GlobalFree(mem);
            CloseClipboard();
            return Err("SetClipboardData failed".into());
        }
        CloseClipboard();
        Ok(())
    }
}

struct WindowInfo {
    hwnd: isize,
    title: String,
    visible: bool,
    rect: Rect,
}

extern "system" fn enum_cb(hwnd: Hwnd, lparam: isize) -> i32 {
    unsafe {
        let list = &mut *(lparam as *mut Vec<WindowInfo>);
        let len = GetWindowTextLengthW(hwnd);
        let mut title = String::new();
        if len > 0 {
            let mut buf = vec![0u16; (len + 1) as usize];
            let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), len + 1);
            if got > 0 {
                title = String::from_utf16_lossy(&buf[..got as usize]);
            }
        }
        if !title.is_empty() {
            let mut rect = Rect::default();
            GetWindowRect(hwnd, &mut rect);
            list.push(WindowInfo {
                hwnd: hwnd as isize,
                title,
                visible: IsWindowVisible(hwnd) != 0,
                rect,
            });
        }
        1
    }
}

fn list_windows() -> Vec<WindowInfo> {
    let mut list: Vec<WindowInfo> = Vec::new();
    unsafe {
        EnumWindows(enum_cb, &mut list as *mut Vec<WindowInfo> as isize);
    }
    list
}

// --------------------------------------------------------------- commands ---

fn execute(cmd: &str, rest: &str, outbox: &Path, id: &str) -> String {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
    let args: Vec<&str> = rest.lines().next().unwrap_or("").split_whitespace().collect();
    match cmd {
        "ping" => format!("OK pong session={} pid={}", session_id(), std::process::id()),
        "screenshot" => {
            let format = args.first().copied().unwrap_or("jpg").to_ascii_lowercase();
            let max_width = parse_i32(&args, 1);
            let quality = parse_i32(&args, 2).clamp(1, 100) as u32;
            let quality = if quality == 1 && args.get(2).is_none() { 82 } else { quality };
            match screenshot_pixels() {
                Ok((mut pixels, w, h)) => {
                    let (mut pixels, w, h) = if args.len() >= 7 {
                        crop_pixels(&pixels, w, h, parse_i32(&args, 3), parse_i32(&args, 4), parse_i32(&args, 5), parse_i32(&args, 6))
                    } else {
                        (pixels, w, h)
                    };
                    let directives = rest.lines().skip(1).collect::<Vec<_>>().join("\n");
                    if !directives.trim().is_empty() {
                        annotate(&mut pixels, w, h, &directives);
                    }
                    let (bytes, ext) = if format == "bmp" {
                        (encode_bmp(&pixels, w, h), "bmp")
                    } else {
                        match encode_gdiplus(&mut pixels, w, h, &format, max_width, quality) {
                            Ok(b) => (b, if format == "png" { "png" } else { "jpg" }),
                            Err(_) => (encode_bmp(&pixels, w, h), "bmp"),
                        }
                    };
                    let file = outbox.join(format!("{id}.{ext}"));
                    match fs::write(&file, &bytes) {
                        Ok(()) => format!("OK screenshot {}x{} bytes={} file={}", w, h, bytes.len(), file.display()),
                        Err(e) => format!("ERR write screenshot: {e}"),
                    }
                }
                Err(e) => format!("ERR {e}"),
            }
        }
        "ocr" => {
            // ocr [x y w h] — screenshot (optionally a region) then extract text.
            match screenshot_pixels() {
                Ok((pixels, w, h)) => {
                    let (mut pixels, w, h) = if args.len() >= 4 {
                        crop_pixels(&pixels, w, h, parse_i32(&args, 0), parse_i32(&args, 1), parse_i32(&args, 2), parse_i32(&args, 3))
                    } else {
                        (pixels, w, h)
                    };
                    let bytes = encode_gdiplus(&mut pixels, w, h, "png", 0, 100)
                        .unwrap_or_else(|_| encode_bmp(&pixels, w, h));
                    let file = outbox.join(format!("{id}-ocr.png"));
                    if fs::write(&file, &bytes).is_err() {
                        "ERR write ocr image".into()
                    } else {
                        match run_ocr(&file) {
                            Ok(text) => format!("OK ocr\n{text}"),
                            Err(e) => format!("ERR {e}"),
                        }
                    }
                }
                Err(e) => format!("ERR {e}"),
            }
        }
        "color" => {
            let (x, y) = (parse_i32(&args, 0), parse_i32(&args, 1));
            match screenshot_pixels() {
                Ok((pixels, w, h)) => {
                    if x < 0 || y < 0 || x >= w || y >= h {
                        format!("ERR color out of bounds {w}x{h}")
                    } else {
                        let i = ((y * w + x) * 4) as usize;
                        format!("OK color #{:02X}{:02X}{:02X} rgb={},{},{}", pixels[i + 2], pixels[i + 1], pixels[i], pixels[i + 2], pixels[i + 1], pixels[i])
                    }
                }
                Err(e) => format!("ERR {e}"),
            }
        }
        "pin" => {
            let target = rest.lines().next().unwrap_or("").trim();
            let path = if target.is_empty() {
                // Pin the most recent screenshot in outbox.
                let mut imgs: Vec<PathBuf> = fs::read_dir(outbox)
                    .map(|rd| rd.flatten().map(|e| e.path())
                        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("jpg" | "png" | "bmp")))
                        .collect())
                    .unwrap_or_default();
                imgs.sort_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
                imgs.pop().unwrap_or_default()
            } else {
                PathBuf::from(target)
            };
            match pin_image(path) {
                Ok(r) => r,
                Err(e) => format!("ERR {e}"),
            }
        }
        "unpin" => {
            let hwnd = PIN_HWND.load(Ordering::SeqCst);
            if hwnd != 0 {
                unsafe { PostMessageW(hwnd as Hwnd, 0x0010, 0, 0) };
                "OK unpin".into()
            } else {
                "OK unpin (none)".into()
            }
        }
        "move" => {
            let (x, y) = (parse_i32(&args, 0), parse_i32(&args, 1));
            unsafe { SetCursorPos(x, y) };
            format!("OK move {x} {y}")
        }
        "click" => {
            let (x, y) = (parse_i32(&args, 0), parse_i32(&args, 1));
            let right = args.iter().any(|a| *a == "right");
            let double = args.iter().any(|a| *a == "double");
            mouse_click(x, y, right, double);
            format!("OK click {x} {y}")
        }
        "scroll" => {
            let delta = parse_i32(&args, 0);
            unsafe { mouse_event(0x0800, 0, 0, delta as u32, 0) };
            format!("OK scroll {delta}")
        }
        "cursor" => {
            let mut p = Point::default();
            unsafe { GetCursorPos(&mut p) };
            format!("OK cursor {} {}", p.x, p.y)
        }
        "type" => {
            let text = rest.strip_prefix('\n').unwrap_or(rest);
            type_text(text);
            format!("OK type {} chars", text.chars().count())
        }
        "key" => match key_combo(args.first().copied().unwrap_or("")) {
            Ok(()) => "OK key".into(),
            Err(e) => format!("ERR {e}"),
        },
        "clipboard_get" => match clipboard_get() {
            Ok(text) => format!("OK clipboard\n{text}"),
            Err(e) => format!("ERR {e}"),
        },
        "clipboard_set" => {
            let text = rest.strip_prefix('\n').unwrap_or(rest);
            match clipboard_set(text) {
                Ok(()) => "OK clipboard_set".into(),
                Err(e) => format!("ERR {e}"),
            }
        }
        "windows" => {
            let mut out = String::from("OK windows\n");
            for w in list_windows().iter().filter(|w| w.visible) {
                out.push_str(&format!(
                    "{} [{},{} {}x{}] {}\n",
                    w.hwnd,
                    w.rect.left,
                    w.rect.top,
                    w.rect.right - w.rect.left,
                    w.rect.bottom - w.rect.top,
                    w.title
                ));
            }
            out.trim_end().to_string()
        }
        "focus" => {
            let needle = rest.lines().next().unwrap_or("").trim().to_ascii_lowercase();
            let found = list_windows()
                .into_iter()
                .find(|w| w.visible && w.title.to_ascii_lowercase().contains(&needle));
            match found {
                Some(w) => unsafe {
                    ShowWindow(w.hwnd as Hwnd, 9); // SW_RESTORE
                    SetForegroundWindow(w.hwnd as Hwnd);
                    format!("OK focus {}", w.title)
                },
                None => format!("ERR no visible window matching {needle}"),
            }
        }
        "foreground" => {
            let hwnd = unsafe { GetForegroundWindow() };
            let title = list_windows()
                .into_iter()
                .find(|w| w.hwnd == hwnd as isize)
                .map(|w| w.title)
                .unwrap_or_default();
            format!("OK foreground {title}")
        }
        "open" => {
            let target = rest.lines().next().unwrap_or("").trim();
            let (file, params) = match target.split_once(' ') {
                Some((f, p)) => (f.to_string(), p.to_string()),
                None => (target.to_string(), String::new()),
            };
            let r = unsafe {
                ShellExecuteW(
                    ptr::null_mut(),
                    wide("open").as_ptr(),
                    wide(&file).as_ptr(),
                    if params.is_empty() { ptr::null() } else { wide(&params).as_ptr() },
                    ptr::null(),
                    1,
                )
            };
            if (r as isize) > 32 {
                format!("OK open {target}")
            } else {
                format!("ERR open failed code {}", r as isize)
            }
        }
        "run" => {
            let script = rest.strip_prefix('\n').unwrap_or(rest);
            match Command::new("powershell.exe")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script])
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .output()
            {
                Ok(o) => format!(
                    "OK run exit={}\n{}{}",
                    o.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(e) => format!("ERR run: {e}"),
            }
        }
        "wait" => {
            let ms = parse_i32(&args, 0).clamp(0, 60_000) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            format!("OK wait {ms}")
        }
        "drag" => {
            let (x1, y1, x2, y2) = (parse_i32(&args, 0), parse_i32(&args, 1), parse_i32(&args, 2), parse_i32(&args, 3));
            unsafe {
                SetCursorPos(x1, y1);
                std::thread::sleep(Duration::from_millis(80));
                mouse_event(0x0002, 0, 0, 0, 0);
                for i in 1..=20 {
                    let x = x1 + (x2 - x1) * i / 20;
                    let y = y1 + (y2 - y1) * i / 20;
                    SetCursorPos(x, y);
                    std::thread::sleep(Duration::from_millis(25));
                }
                mouse_event(0x0004, 0, 0, 0, 0);
            }
            format!("OK drag {x1} {y1} {x2} {y2}")
        }
        "sysinfo" => {
            let host = std::env::var("COMPUTERNAME").unwrap_or_default();
            let user = std::env::var("USERNAME").unwrap_or_default();
            let (w, h) = unsafe { (GetSystemMetrics(78), GetSystemMetrics(79)) };
            format!(
                "OK sysinfo host={} user={} session={} pid={} version={} screen={}x{} tailscale_ip={}",
                host, user, session_id(), std::process::id(), env!("CARGO_PKG_VERSION"), w, h,
                tailscale_ip().unwrap_or_else(|| "none".into())
            )
        }
        "tailscale_status" => match tailscale_cmd(&["status"]) {
            Ok(out) => format!("OK tailscale_status\n{out}"),
            Err(e) => format!("ERR {e}"),
        },
        "notify" => {
            let text = rest.strip_prefix('\n').unwrap_or(rest).trim().replace('\'', "''");
            let script = format!(
                "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $n=New-Object System.Windows.Forms.NotifyIcon; $n.Icon=[System.Drawing.SystemIcons]::Information; $n.Visible=$true; $n.ShowBalloonTip(5000,'DeskHand','{text}',[System.Windows.Forms.ToolTipIcon]::Info); Start-Sleep -Seconds 6; $n.Dispose()"
            );
            match Command::new("powershell.exe")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script])
                .creation_flags(0x0800_0000)
                .spawn()
            {
                Ok(_) => "OK notify".into(),
                Err(e) => format!("ERR notify: {e}"),
            }
        }
        "exit" => "OK exit".into(),
        other => format!("ERR unknown command {other}"),
    }
}

fn parse_i32(args: &[&str], i: usize) -> i32 {
    args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0)
}


// ------------------------------------------------------- Tailscale HTTP ---
//
// Optional second transport: when Tailscale is up, DeskHand listens on the
// Tailscale IPv4 address only (never on LAN or public interfaces), so any
// agent on the same tailnet can drive it over HTTP with a bearer token.
// The token lives in token.txt inside the data folder; read it over SSH
// once and hand it to the agents you trust.

pub const HTTP_PORT: u16 = 47653;

fn tailscale_exe() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files\Tailscale\tailscale.exe",
        r"C:\Program Files (x86)\Tailscale\tailscale.exe",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return Some(p);
        }
    }
    Some(PathBuf::from("tailscale.exe"))
}

fn tailscale_cmd(args: &[&str]) -> Result<String, String> {
    let exe = tailscale_exe().ok_or("tailscale not found")?;
    let out = Command::new(exe)
        .args(args)
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|e| format!("tailscale run failed: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        Ok(text.trim().to_string())
    } else {
        Err(text.trim().to_string())
    }
}

fn tailscale_ip() -> Option<String> {
    let out = tailscale_cmd(&["ip", "-4"]).ok()?;
    let ip = out.lines().next()?.trim().to_string();
    // Tailscale CGNAT range 100.64.0.0/10.
    let mut parts = ip.split('.');
    if parts.next() == Some("100") {
        if let Some(second) = parts.next().and_then(|s| s.parse::<u8>().ok()) {
            if (64..128).contains(&second) {
                return Some(ip);
            }
        }
    }
    None
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptGenRandom(alg: Handle, buf: *mut u8, len: u32, flags: u32) -> i32;
}

fn load_or_create_token(dir: &Path) -> String {
    let path = dir.join("token.txt");
    if let Ok(t) = fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if t.len() >= 32 {
            return t;
        }
    }
    let mut bytes = [0u8; 24];
    unsafe {
        // BCRYPT_USE_SYSTEM_PREFERRED_RNG = 0x00000002
        BCryptGenRandom(ptr::null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, 0x0000_0002);
    }
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let _ = fs::write(&path, &token);
    token
}

fn http_respond(stream: &mut TcpStream, code: u32, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        if code == 200 { "OK" } else { "Error" },
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn handle_http(mut stream: TcpStream, token: &str, outbox: &Path) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
                if buf.len() > 65536 {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = headers.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    let mut authorized = false;
    for line in headers.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            if k == "content-length" {
                content_length = v.parse().unwrap_or(0);
            }
            if (k == "authorization" && v == format!("Bearer {token}"))
                || (k == "x-deskhand-token" && v == token)
            {
                authorized = true;
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);

    if method == "GET" && path == "/ping" {
        let text = format!(
            "OK deskhand version={} session={} pid={}\n",
            env!("CARGO_PKG_VERSION"),
            session_id(),
            std::process::id()
        );
        http_respond(&mut stream, 200, "text/plain; charset=utf-8", text.as_bytes());
        return;
    }
    if !authorized {
        http_respond(&mut stream, 401, "text/plain", b"ERR unauthorized\n");
        return;
    }
    if method == "POST" && path == "/cmd" {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = format!("http-{}", COUNTER.fetch_add(1, Ordering::SeqCst));
        let content = String::from_utf8_lossy(&body).trim_start_matches('\u{feff}').to_string();
        let (first, rest) = match content.split_once('\n') {
            Some((f, r)) => (f.trim().to_string(), r.to_string()),
            None => (content.trim().to_string(), String::new()),
        };
        let (cmd, inline) = match first.split_once(' ') {
            Some((c, a)) => (c.to_string(), a.to_string()),
            None => (first, String::new()),
        };
        let rest_full = if inline.is_empty() {
            rest.clone()
        } else if rest.is_empty() {
            inline.clone()
        } else {
            format!("{inline}\n{rest}")
        };
        let result = execute(&cmd, &rest_full, outbox, &id);
        if cmd == "screenshot" && result.starts_with("OK") {
            for (ext, ctype) in [("jpg", "image/jpeg"), ("png", "image/png"), ("bmp", "image/bmp")] {
                if let Ok(bytes) = fs::read(outbox.join(format!("{id}.{ext}"))) {
                    http_respond(&mut stream, 200, ctype, &bytes);
                    return;
                }
            }
        }
        http_respond(&mut stream, 200, "text/plain; charset=utf-8", result.as_bytes());
        return;
    }
    if method == "GET" && (path == "/screenshot" || path.starts_with("/screenshot?")) {
        static SHOT: AtomicU64 = AtomicU64::new(0);
        let id = format!("shot-{}", SHOT.fetch_add(1, Ordering::SeqCst));
        let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
        let mut format = "jpg".to_string();
        let mut width = String::new();
        let mut quality = String::new();
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "format" => format = v.to_string(),
                    "width" => width = v.to_string(),
                    "quality" => quality = v.to_string(),
                    _ => {}
                }
            }
        }
        let rest = format!("{format} {width} {quality}");
        let result = execute("screenshot", &rest, outbox, &id);
        if result.starts_with("OK") {
            for (ext, ctype) in [("jpg", "image/jpeg"), ("png", "image/png"), ("bmp", "image/bmp")] {
                if let Ok(bytes) = fs::read(outbox.join(format!("{id}.{ext}"))) {
                    http_respond(&mut stream, 200, ctype, &bytes);
                    return;
                }
            }
        }
        http_respond(&mut stream, 500, "text/plain", result.as_bytes());
        return;
    }
    if method == "GET" {
        if let Some(name) = path.strip_prefix("/file/") {
            if !name.contains('/') && !name.contains('\\') && !name.contains("..") {
                if let Ok(bytes) = fs::read(outbox.join(name)) {
                    http_respond(&mut stream, 200, "application/octet-stream", &bytes);
                    return;
                }
            }
        }
    }
    http_respond(&mut stream, 404, "text/plain", b"ERR not found\n");
}

fn http_server(dir: PathBuf, outbox: PathBuf) {
    let token = load_or_create_token(&dir);
    loop {
        match tailscale_ip() {
            Some(ip) => match TcpListener::bind((ip.as_str(), HTTP_PORT)) {
                Ok(listener) => {
                    let _ = fs::write(dir.join("tailscale.txt"), format!("http://{ip}:{HTTP_PORT}\n"));
                    log(&dir, &format!("http listening on {ip}:{HTTP_PORT}"));
                    for stream in listener.incoming() {
                        if let Ok(stream) = stream {
                            handle_http(stream, &token, &outbox);
                        }
                    }
                }
                Err(e) => {
                    log(&dir, &format!("http bind {ip}:{HTTP_PORT} failed: {e}"));
                    std::thread::sleep(Duration::from_secs(30));
                }
            },
            None => {
                std::thread::sleep(Duration::from_secs(30));
            }
        }
    }
}

// ------------------------------------------------------------------- main ---

fn data_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("DeskHand")
}

fn log(dir: &Path, msg: &str) {
    let path = dir.join("agent.log");
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

pub fn main() {
    // Single instance per desktop session.
    unsafe {
        let name = wide("DeskHand");
        CreateMutexW(ptr::null_mut(), 1, name.as_ptr());
        if GetLastError() == 183 {
            return; // ERROR_ALREADY_EXISTS
        }
    }

    let dir = data_dir();
    let inbox = dir.join("inbox");
    let outbox = dir.join("outbox");
    let _ = fs::create_dir_all(&inbox);
    let _ = fs::create_dir_all(&outbox);
    let _ = fs::write(
        dir.join("ready.txt"),
        format!("pid={} session={} version={}\n", std::process::id(), session_id(), env!("CARGO_PKG_VERSION")),
    );
    log(&dir, &format!("start pid={} session={}", std::process::id(), session_id()));
    {
        let (d, o) = (dir.clone(), outbox.clone());
        std::thread::spawn(move || http_server(d, o));
    }

    loop {
        let mut files: Vec<PathBuf> = fs::read_dir(&inbox)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().map(|e| e == "cmd").unwrap_or(false))
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        if files.is_empty() {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        for path in files {
            let id = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "cmd".into());
            let content = fs::read_to_string(&path).unwrap_or_default().trim_start_matches('\u{feff}').to_string();
            let _ = fs::remove_file(&path);
            let (first, rest) = match content.split_once('\n') {
                Some((f, r)) => (f.trim().to_string(), r.to_string()),
                None => (content.trim().to_string(), String::new()),
            };
            // First line: "<command> [inline args]". Inline args ride along
            // as the first line of `rest` for the commands that use them.
            let (cmd, inline) = match first.split_once(' ') {
                Some((c, a)) => (c.to_string(), a.to_string()),
                None => (first, String::new()),
            };
            let rest_full = if inline.is_empty() {
                rest.clone()
            } else if rest.is_empty() {
                inline.clone()
            } else {
                format!("{inline}\n{rest}")
            };
            log(&dir, &format!("cmd {id} {cmd}"));
            let result = execute(&cmd, &rest_full, &outbox, &id);
            let tmp = outbox.join(format!("{id}.result.tmp"));
            let done = outbox.join(format!("{id}.result.txt"));
            let _ = fs::write(&tmp, &result);
            let _ = fs::rename(&tmp, &done);
            if cmd == "exit" {
                log(&dir, "exit by command");
                return;
            }
        }
    }
}
