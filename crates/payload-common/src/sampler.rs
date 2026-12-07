//! Thread sampler (`WAL_SAMPLE=1`): where the busiest threads of this process spend their time.
//! After `WAL_SAMPLE_DELAY` seconds (default 60), for `WAL_SAMPLE_SECS` seconds (default 40):
//! every 10 s the threads the game's own module started are sampled for half a second (every
//! 5 ms; Wine on macOS reports no thread CPU times) and the two seen most often outside ntdll
//! or win32u (where a waiting thread sits) are picked; then about every millisecond each is suspended, its
//! instruction pointer read and resumed. At the
//! end the log gets, per thread: its start address, its CPU use, its samples by module and the
//! 30 most sampled addresses (module + offset, and 4 KiB regions of the code).
//!
//! macOS's `sample` cannot see inside the code Rosetta translates; this runs inside Wine, where
//! a thread's context is the x86-64 one.
use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use crate::log;

type Handle = *mut c_void;

#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread_id: u32,
    owner_process_id: u32,
    base_pri: i32,
    delta_pri: i32,
    flags: u32,
}

#[repr(C, align(16))]
struct Context([u8; 1232]);

const CONTEXT_FLAGS: usize = 0x30;
const CONTEXT_RIP: usize = 0xF8;
const CONTEXT_CONTROL: u32 = 0x0010_0001;
const TH32CS_SNAPTHREAD: u32 = 4;
const THREAD_ALL_ACCESS: u32 = 0x1F_FFFF;

unsafe extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Thread32First(snap: Handle, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snap: Handle, entry: *mut ThreadEntry) -> i32;
    fn OpenThread(access: u32, inherit: i32, tid: u32) -> Handle;
    fn SuspendThread(h: Handle) -> u32;
    fn ResumeThread(h: Handle) -> u32;
    fn GetThreadContext(h: Handle, ctx: *mut Context) -> i32;
    fn CloseHandle(h: Handle) -> i32;
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn GetModuleHandleExW(flags: u32, addr: *const c_void, module: *mut usize) -> i32;
    fn GetModuleFileNameW(module: usize, name: *mut u16, size: u32) -> u32;
    fn GetModuleHandleW(name: *const u16) -> usize;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationThread(h: Handle, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
}

fn secs(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// Starts the sampler when `WAL_SAMPLE=1`.
pub fn init() {
    if !std::env::var("WAL_SAMPLE").is_ok_and(|v| v == "1") {
        return;
    }
    let delay = secs("WAL_SAMPLE_DELAY", 60);
    let length = secs("WAL_SAMPLE_SECS", 40);
    log!("sampler: on, from {delay} s for {length} s");
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(delay));
        run(length);
    });
}

struct Thread {
    handle: Handle,
    rips: HashMap<u64, u32>,
    samples: u32,
    failed: u32,
}

fn thread_ids() -> Vec<u32> {
    let me = unsafe { GetCurrentProcessId() };
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    let mut out = Vec::new();
    if snap.is_null() || snap as isize == -1 {
        return out;
    }
    let mut e = ThreadEntry { size: size_of::<ThreadEntry>() as u32, usage: 0, thread_id: 0, owner_process_id: 0, base_pri: 0, delta_pri: 0, flags: 0 };
    let mut ok = unsafe { Thread32First(snap, &mut e) };
    while ok != 0 {
        if e.owner_process_id == me {
            out.push(e.thread_id);
        }
        ok = unsafe { Thread32Next(snap, &mut e) };
    }
    unsafe { CloseHandle(snap) };
    out
}

/// `module.dll+0x1234`, or the bare address outside every module (Wine's Unix side, JIT code).
fn place(addr: u64) -> (String, u64) {
    let mut module = 0usize;
    // FROM_ADDRESS | UNCHANGED_REFCOUNT
    if addr == 0 || unsafe { GetModuleHandleExW(4 | 2, addr as *const c_void, &mut module) } == 0 {
        return ("?".into(), addr);
    }
    let mut name = [0u16; 260];
    let n = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) } as usize;
    let full = String::from_utf16_lossy(&name[..n]);
    let short = full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string();
    (short, addr - module as u64)
}

fn start_address(h: Handle) -> u64 {
    let mut a: u64 = 0;
    // ThreadQuerySetWin32StartAddress
    unsafe { NtQueryInformationThread(h, 9, (&mut a as *mut u64).cast(), 8, std::ptr::null_mut()) };
    a
}

/// The thread's instruction pointer: suspended, its context read, resumed.
fn rip_of(h: Handle, ctx: &mut Context) -> Option<u64> {
    if unsafe { SuspendThread(h) } == u32::MAX {
        return None;
    }
    ctx.0[CONTEXT_FLAGS..CONTEXT_FLAGS + 4].copy_from_slice(&CONTEXT_CONTROL.to_le_bytes());
    let ok = unsafe { GetThreadContext(h, ctx) } != 0;
    unsafe { ResumeThread(h) };
    ok.then(|| u64::from_le_bytes(ctx.0[CONTEXT_RIP..CONTEXT_RIP + 8].try_into().unwrap()))
}

fn run(length: u64) {
    let me = unsafe { GetCurrentThreadId() };
    let mut threads: HashMap<u32, Thread> = HashMap::new();
    let end = Instant::now() + Duration::from_secs(length);
    let mut ctx = Context([0; 1232]);
    let mut seconds = 0u32;
    let mut targets: Vec<u32> = Vec::new();
    while Instant::now() < end {
        // the CPU time of each thread in the last second: the two busiest are sampled
        for tid in thread_ids() {
            if tid == me || threads.contains_key(&tid) {
                continue;
            }
            let h = unsafe { OpenThread(THREAD_ALL_ACCESS, 0, tid) };
            if !h.is_null() {
                threads.insert(tid, Thread { handle: h, rips: HashMap::new(), samples: 0, failed: 0 });
            }
        }
        let exe = place(unsafe { GetModuleHandleW(std::ptr::null()) } as u64 + 0x1000).0;
        if seconds % 10 == 0 {
            // which of the game module's threads run (outside ntdll) most
            let mut running: HashMap<u32, u32> = HashMap::new();
            let candidates: Vec<u32> = threads.iter().filter(|(_, t)| place(start_address(t.handle)).0 == exe).map(|(&tid, _)| tid).collect();
            let probe_end = Instant::now() + Duration::from_millis(500);
            while Instant::now() < probe_end {
                for tid in &candidates {
                    if let Some(rip) = rip_of(threads[tid].handle, &mut ctx) {
                        if !matches!(place(rip).0.as_str(), "ntdll.dll" | "win32u.dll") {
                            *running.entry(*tid).or_default() += 1;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut busy: Vec<(u32, u32)> = running.into_iter().map(|(tid, n)| (n, tid)).collect();
            busy.sort_unstable_by(|a, b| b.cmp(a));
            targets = busy.iter().take(2).map(|&(_, tid)| tid).collect();
            log!("sampler: busiest of {} game threads: {:?}", candidates.len(), busy.iter().take(4).collect::<Vec<_>>());
        }
        let second = Instant::now() + Duration::from_secs(1);
        while Instant::now() < second {
            for tid in &targets {
                let t = threads.get_mut(tid).unwrap();
                match rip_of(t.handle, &mut ctx) {
                    Some(rip) => {
                        *t.rips.entry(rip).or_default() += 1;
                        t.samples += 1;
                    }
                    None => t.failed += 1,
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        seconds += 1;
    }
    report(&threads, seconds);
}

fn report(threads: &HashMap<u32, Thread>, seconds: u32) {
    let mut sampled: Vec<(&u32, &Thread)> = threads.iter().filter(|(_, t)| t.samples > 0).collect();
    sampled.sort_unstable_by(|a, b| b.1.samples.cmp(&a.1.samples));
    log!("sampler: {seconds} s, {} threads sampled", sampled.len());
    for (tid, t) in sampled {
        let (sm, so) = place(start_address(t.handle));
        // 100 ns units over `seconds` seconds
        log!("sampler: thread {tid} (start {sm}+{so:#x}): {} samples, {} failed", t.samples, t.failed);
        let total = t.samples as f64;
        let mut modules: HashMap<String, u32> = HashMap::new();
        let mut exact: HashMap<(String, u64), u32> = HashMap::new();
        let mut regions: HashMap<(String, u64), u32> = HashMap::new();
        for (&rip, &n) in &t.rips {
            let (m, off) = place(rip);
            *modules.entry(m.clone()).or_default() += n;
            *exact.entry((m.clone(), off)).or_default() += n;
            *regions.entry((m, off & !0xFFF)).or_default() += n;
        }
        let mut modules: Vec<_> = modules.into_iter().collect();
        modules.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        for (m, n) in modules.iter().take(12) {
            log!("sampler:   module {m}: {:.1}%", *n as f64 * 100.0 / total);
        }
        let mut regions: Vec<_> = regions.into_iter().collect();
        regions.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        for ((m, off), n) in regions.iter().take(20) {
            log!("sampler:   region {m}+{off:#x}: {:.1}%", *n as f64 * 100.0 / total);
        }
        let mut exact: Vec<_> = exact.into_iter().collect();
        exact.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        for ((m, off), n) in exact.iter().take(30) {
            log!("sampler:   at {m}+{off:#x}: {:.1}%", *n as f64 * 100.0 / total);
        }
    }
    for t in threads.values() {
        unsafe { CloseHandle(t.handle) };
    }
}
