//! Frame rate log (`WAL_FPS_LOG=1`): at each D3D11 `Present` the frame time is taken; once a
//! second the log gets one line: frames, average fps, the slowest frame, the frames over
//! 1/60 s (17.5 ms), and the current scene (`set_scene`, e.g. the last map package opened).
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
use windows_sys::core::GUID;

use crate::log;

struct State {
    last: Option<Instant>,
    window_start: Option<Instant>,
    frames: u32,
    worst_ms: f64,
    slow: u32,
}

static STATE: Mutex<State> = Mutex::new(State { last: None, window_start: None, frames: 0, worst_ms: 0.0, slow: 0 });
static SCENE: Mutex<String> = Mutex::new(String::new());

pub fn enabled() -> bool {
    std::env::var("WAL_FPS_LOG").is_ok_and(|v| v == "1")
}

static LOAD_A: AtomicUsize = AtomicUsize::new(0);
static LOAD_W: AtomicUsize = AtomicUsize::new(0);
static LOAD_EX_A: AtomicUsize = AtomicUsize::new(0);
static LOAD_EX_W: AtomicUsize = AtomicUsize::new(0);
static GET_PROC: AtomicUsize = AtomicUsize::new(0);

/// Starts the log when `WAL_FPS_LOG=1`: the module `base`'s `LoadLibrary` calls are watched,
/// the swap chain creation is hooked as soon as `dxgi.dll` is in (before the game uses it).
pub fn init(base: usize) {
    if !enabled() {
        return;
    }
    unsafe {
        for (name, f, orig) in [
            ("LoadLibraryA", load_a as *const () as usize, &LOAD_A),
            ("LoadLibraryW", load_w as *const () as usize, &LOAD_W),
            ("LoadLibraryExA", load_ex_a as *const () as usize, &LOAD_EX_A),
            ("LoadLibraryExW", load_ex_w as *const () as usize, &LOAD_EX_W),
            ("GetProcAddress", get_proc_address as *const () as usize, &GET_PROC),
        ] {
            if let Some(o) = crate::iat::hook_module(base, "kernel32.dll", name, f) {
                orig.store(o, Ordering::Relaxed);
            }
        }
        // Direct3D 9 (Unreal Engine 3's default renderer): its device's Present
        if let Some(o) = crate::iat::hook_module(base, "d3d9.dll", "Direct3DCreate9", d3d9_create as *const () as usize) {
            D3D9_CREATE.store(o, Ordering::Relaxed);
        }
    }
    log!("fps: frame rate log on");
}

unsafe extern "system" fn load_a(name: *const u8) -> P {
    let f: unsafe extern "system" fn(*const u8) -> P = unsafe { std::mem::transmute(LOAD_A.load(Ordering::Relaxed)) };
    unsafe { f(name) }
}
unsafe extern "system" fn load_w(name: *const u16) -> P {
    let f: unsafe extern "system" fn(*const u16) -> P = unsafe { std::mem::transmute(LOAD_W.load(Ordering::Relaxed)) };
    unsafe { f(name) }
}
unsafe extern "system" fn load_ex_a(name: *const u8, file: P, flags: u32) -> P {
    let f: unsafe extern "system" fn(*const u8, P, u32) -> P = unsafe { std::mem::transmute(LOAD_EX_A.load(Ordering::Relaxed)) };
    unsafe { f(name, file, flags) }
}
unsafe extern "system" fn load_ex_w(name: *const u16, file: P, flags: u32) -> P {
    let f: unsafe extern "system" fn(*const u16, P, u32) -> P = unsafe { std::mem::transmute(LOAD_EX_W.load(Ordering::Relaxed)) };
    unsafe { f(name, file, flags) }
}

/// The scene the next lines are tagged with.
pub fn set_scene(scene: &str) {
    let mut s = SCENE.lock().unwrap();
    if *s != scene {
        *s = scene.to_string();
        log!("fps: scene {scene}");
    }
}

fn on_present(_swap: *mut c_void) {
    let now = Instant::now();
    let mut st = STATE.lock().unwrap();
    if let Some(last) = st.last {
        let ms = now.duration_since(last).as_secs_f64() * 1000.0;
        st.frames += 1;
        if ms > st.worst_ms {
            st.worst_ms = ms;
        }
        if ms > 17.5 {
            st.slow += 1;
        }
    }
    st.last = Some(now);
    let start = *st.window_start.get_or_insert(now);
    let elapsed = now.duration_since(start).as_secs_f64();
    if elapsed >= 1.0 {
        let fps = st.frames as f64 / elapsed;
        let scene = SCENE.lock().unwrap().clone();
        log!("fps: {fps:.1} avg, worst {:.1} ms, {} slow of {} [{scene}]", st.worst_ms, st.slow, st.frames);
        st.window_start = Some(now);
        st.frames = 0;
        st.worst_ms = 0.0;
        st.slow = 0;
    }
}

type P = *mut c_void;

const IID_DXGI_DEVICE: GUID = GUID::from_u128(0x54ec77fa_1377_44e6_8c32_88fd5f44c84c);
const IID_FACTORY: GUID = GUID::from_u128(0x7b7166ec_21c7_44ae_b21a_c9ae321ae369);
const IID_FACTORY1: GUID = GUID::from_u128(0x770aae78_f26f_4dba_a829_253c83d1b387);
const IID_FACTORY2: GUID = GUID::from_u128(0x50c83a1c_e072_4c48_87b0_3630fa36a6d0);

fn guid_eq(a: *const GUID, b: &GUID) -> bool {
    !a.is_null() && unsafe { std::slice::from_raw_parts(a as *const u8, 16) == std::slice::from_raw_parts(b as *const GUID as *const u8, 16) }
}

/// The vtable entries replaced: the entry's address, the original function. A vtable is per
/// class (and per interface of a class): each keeps its own original.
static ORIGS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

fn slot(obj: P, index: usize) -> *mut usize {
    unsafe { (*(obj as *const *mut usize)).add(index) }
}

unsafe fn patch(obj: P, index: usize, hook: usize) {
    let slot = slot(obj, index);
    let mut origs = ORIGS.lock().unwrap();
    if unsafe { *slot } == hook || origs.iter().any(|(s, _)| *s == slot as usize) {
        return;
    }
    let mut old = 0;
    unsafe {
        VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut old);
        origs.push((slot as usize, *slot));
        *slot = hook;
        VirtualProtect(slot.cast(), 8, old, &mut old);
    }
}

/// The original of the entry `index` of `obj`'s vtable.
fn orig(obj: P, index: usize) -> usize {
    let s = slot(obj, index) as usize;
    ORIGS.lock().unwrap().iter().find(|(a, _)| *a == s).map(|(_, o)| *o).unwrap_or(0)
}

fn release(obj: P) {
    let f: unsafe extern "system" fn(P) -> u32 = unsafe { std::mem::transmute(*slot(obj, 2)) };
    unsafe { f(obj) };
}

/// A factory the game holds (`iid` the interface it is): its swap chain creations and
/// QueryInterface hooked.
fn hook_factory(factory: P, iid: *const GUID) {
    let two = guid_eq(iid, &IID_FACTORY2);
    unsafe {
        patch(factory, 0, factory_qi as *const () as usize);
        patch(factory, 10, create_swap_chain as *const () as usize);
        if two {
            patch(factory, 15, create_swap_chain_hwnd as *const () as usize);
        }
    }
}

fn hook_swap(swap: P) {
    unsafe {
        patch(swap, 8, present as *const () as usize);
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| log!("fps: present hooked"));
}

unsafe extern "system" fn factory_qi(obj: P, iid: *const GUID, out: *mut P) -> i32 {
    let f: unsafe extern "system" fn(P, *const GUID, *mut P) -> i32 = unsafe { std::mem::transmute(orig(obj, 0)) };
    let hr = unsafe { f(obj, iid, out) };
    if hr >= 0 && !out.is_null() && unsafe { !(*out).is_null() }
        && (guid_eq(iid, &IID_FACTORY) || guid_eq(iid, &IID_FACTORY1) || guid_eq(iid, &IID_FACTORY2))
    {
        hook_factory(unsafe { *out }, iid);
    }
    hr
}

unsafe extern "system" fn create_swap_chain(factory: P, device: P, desc: P, out: *mut P) -> i32 {
    let f: unsafe extern "system" fn(P, P, P, *mut P) -> i32 = unsafe { std::mem::transmute(orig(factory, 10)) };
    let hr = unsafe { f(factory, device, desc, out) };
    if hr >= 0 && !out.is_null() && unsafe { !(*out).is_null() } {
        hook_swap(unsafe { *out });
    }
    hr
}

unsafe extern "system" fn create_swap_chain_hwnd(factory: P, device: P, hwnd: P, desc: P, fs: P, output: P, out: *mut P) -> i32 {
    let f: unsafe extern "system" fn(P, P, P, P, P, P, *mut P) -> i32 = unsafe { std::mem::transmute(orig(factory, 15)) };
    let hr = unsafe { f(factory, device, hwnd, desc, fs, output, out) };
    if hr >= 0 && !out.is_null() && unsafe { !(*out).is_null() } {
        hook_swap(unsafe { *out });
    }
    hr
}

unsafe extern "system" fn present(swap: P, sync: u32, flags: u32) -> i32 {
    if flags & 1 == 0 {
        on_present(swap);
    }
    let f: unsafe extern "system" fn(P, u32, u32) -> i32 = unsafe { std::mem::transmute(orig(swap, 8)) };
    unsafe { f(swap, sync, flags) }
}

static CREATE_FACTORY: AtomicUsize = AtomicUsize::new(0);
static CREATE_DEVICE: AtomicUsize = AtomicUsize::new(0);

/// `GetProcAddress`: the game's `CreateDXGIFactory` and `D3D11CreateDevice` are wrapped.
unsafe extern "system" fn get_proc_address(module: P, name: *const u8) -> usize {
    let f: unsafe extern "system" fn(P, *const u8) -> usize = unsafe { std::mem::transmute(GET_PROC.load(Ordering::Relaxed)) };
    let r = unsafe { f(module, name) };
    // an ordinal is below 0x10000
    if r != 0 && (name as usize) > 0xffff {
        let n = unsafe { std::ffi::CStr::from_ptr(name as *const std::ffi::c_char) }.to_bytes();
        if n == b"CreateDXGIFactory" || n == b"CreateDXGIFactory1" {
            CREATE_FACTORY.store(r, Ordering::Relaxed);
            return create_factory as *const () as usize;
        }
        if n == b"D3D11CreateDevice" {
            CREATE_DEVICE.store(r, Ordering::Relaxed);
            return create_device as *const () as usize;
        }
    }
    r
}

unsafe extern "system" fn create_factory(iid: *const GUID, out: *mut P) -> i32 {
    let f: unsafe extern "system" fn(*const GUID, *mut P) -> i32 = unsafe { std::mem::transmute(CREATE_FACTORY.load(Ordering::Relaxed)) };
    let hr = unsafe { f(iid, out) };
    if hr >= 0 && !out.is_null() && unsafe { !(*out).is_null() } {
        hook_factory(unsafe { *out }, iid);
        log!("fps: game factory hooked");
    }
    hr
}

/// `D3D11CreateDevice`: the device's own factory (device -> adapter -> factory) hooked too.
unsafe extern "system" fn create_device(adapter: P, driver: u32, software: P, flags: u32, levels: P, n: u32, sdk: u32, device: *mut P, level: P, context: *mut P) -> i32 {
    let f: unsafe extern "system" fn(P, u32, P, u32, P, u32, u32, *mut P, P, *mut P) -> i32 =
        unsafe { std::mem::transmute(CREATE_DEVICE.load(Ordering::Relaxed)) };
    let hr = unsafe { f(adapter, driver, software, flags, levels, n, sdk, device, level, context) };
    if hr >= 0 && !device.is_null() && unsafe { !(*device).is_null() } {
        let dev = unsafe { *device };
        let qi: unsafe extern "system" fn(P, *const GUID, *mut P) -> i32 = unsafe { std::mem::transmute(*slot(dev, 0)) };
        let mut dxgi_dev: P = std::ptr::null_mut();
        if unsafe { qi(dev, &IID_DXGI_DEVICE, &mut dxgi_dev) } >= 0 && !dxgi_dev.is_null() {
            let get_adapter: unsafe extern "system" fn(P, *mut P) -> i32 = unsafe { std::mem::transmute(*slot(dxgi_dev, 7)) };
            let mut ad: P = std::ptr::null_mut();
            if unsafe { get_adapter(dxgi_dev, &mut ad) } >= 0 && !ad.is_null() {
                let get_parent: unsafe extern "system" fn(P, *const GUID, *mut P) -> i32 = unsafe { std::mem::transmute(*slot(ad, 6)) };
                let mut factory: P = std::ptr::null_mut();
                if unsafe { get_parent(ad, &IID_FACTORY, &mut factory) } >= 0 && !factory.is_null() {
                    hook_factory(factory, &IID_FACTORY);
                    log!("fps: device factory hooked");
                    release(factory);
                }
                release(ad);
            }
            release(dxgi_dev);
        }
    }
    hr
}

static D3D9_CREATE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn d3d9_create(sdk: u32) -> P {
    let f: unsafe extern "system" fn(u32) -> P = unsafe { std::mem::transmute(D3D9_CREATE.load(Ordering::Relaxed)) };
    let d3d = unsafe { f(sdk) };
    if !d3d.is_null() {
        // IDirect3D9::CreateDevice
        unsafe { patch(d3d, 16, d3d9_create_device as *const () as usize) };
    }
    d3d
}

unsafe extern "system" fn d3d9_create_device(d3d: P, adapter: u32, kind: u32, window: P, flags: u32, params: P, out: *mut P) -> i32 {
    let f: unsafe extern "system" fn(P, u32, u32, P, u32, P, *mut P) -> i32 = unsafe { std::mem::transmute(orig(d3d, 16)) };
    let hr = unsafe { f(d3d, adapter, kind, window, flags, params, out) };
    if hr >= 0 && !out.is_null() && unsafe { !(*out).is_null() } {
        // IDirect3DDevice9::Present
        unsafe { patch(*out, 17, d3d9_present as *const () as usize) };
        // D3DPRESENT_PARAMETERS: BackBufferWidth, BackBufferHeight first
        let (w, h) = if params.is_null() { (0, 0) } else { unsafe { (*(params as *const u32), *(params as *const u32).add(1)) } };
        log!("fps: d3d9 present hooked, back buffer {w}x{h}");
    }
    hr
}

unsafe extern "system" fn d3d9_present(dev: P, src: P, dst: P, window: P, region: P) -> i32 {
    on_present(dev);
    let f: unsafe extern "system" fn(P, P, P, P, P) -> i32 = unsafe { std::mem::transmute(orig(dev, 17)) };
    unsafe { f(dev, src, dst, window, region) }
}
