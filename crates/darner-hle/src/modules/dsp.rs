//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Computed convolution commands run on dedicated DSP worker threads
//! and complete there (`DARNER_DSP_ASYNC`, on unless `0`;
//! `DARNER_DSP_THREADS`, default 2, range 1..=8; `DARNER_AUDIO_OFFLOAD=0`
//! disables both APU and DSP offload), as on the console's DSP beside its CPU;
//! non-convolved silence streams complete synchronously when submitted.
//!
//! Mono convolutions of 1024-frame blocks, the only kind the title has been
//! seen to use, are computed here ([`convolve`]): reverb, and the speakers in
//! the world (TVs, phone calls), whose sound goes through the DSP alone.
//! `DARNER_DSP_CONVOLVE=0` turns that off.
//!
//! Async offload architecture adapted from `ReTerryDavis/ReVIctory` PR `#37`
//! (`073fc17`, `GPL-3.0`).
// shortcut: stereo and 512-frame convolutions and the other block transforms
// are not computed; their outputs are zeros.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

mod convolve;

/// Whether mono convolutions are computed (`DARNER_DSP_CONVOLVE=0`: not).
fn convolve_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_DSP_CONVOLVE").is_none_or(|v| v != "0"))
}

/// What the computed convolutions are scaled by: `DARNER_DSP_GAIN`, else 2.
/// The hardware's own scaling is not known. With the textbook 1/2048 of the
/// inverse FFT, TVs and phone calls sounded quiet next to the rest of the
/// mix; twice that sounded right by ear.
const GAIN: f32 = 2.0;

fn gain() -> f32 {
    static GAIN_SET: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *GAIN_SET.get_or_init(|| {
        std::env::var("DARNER_DSP_GAIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(GAIN)
    })
}

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

/// Bounded per-worker queue capacity to prevent unbounded memory growth.
const WORKER_QUEUE_CAPACITY: usize = 256;
/// Upper bound on cached input scratch buffers per stream.
const MAX_SPARE_BUFFERS: usize = 4;

/// Monotonic activation ID for deterministic per-stream worker sharding.
static NEXT_STREAM_ID: AtomicU32 = AtomicU32::new(0);
/// Commands submitted while the stream's previous block was still running.
static LATE: AtomicU64 = AtomicU64::new(0);

/// Pure helper for env opt-out parsing (`DARNER_AUDIO_OFFLOAD` and `DARNER_DSP_ASYNC`).
fn async_enabled_from(global: Option<&str>, module: Option<&str>) -> bool {
    global.is_none_or(|v| v.trim() != "0") && module.is_none_or(|v| v.trim() != "0")
}

/// `DARNER_AUDIO_OFFLOAD` / `DARNER_DSP_ASYNC` (on unless `0`); disabled by
/// default in unit tests unless a test explicitly enables async mode.
fn asynchronous() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let global = std::env::var("DARNER_AUDIO_OFFLOAD").ok();
        let module = std::env::var("DARNER_DSP_ASYNC").ok();
        let on = !cfg!(test) && async_enabled_from(global.as_deref(), module.as_deref());
        tracing::info!(
            on,
            threads = threads(),
            "audio DSP: convolution on worker threads (DARNER_DSP_ASYNC / DARNER_AUDIO_OFFLOAD)"
        );
        on
    })
}

/// `DARNER_DSP_THREADS` (default 2, clamped to 1..=8).
fn threads() -> usize {
    std::env::var("DARNER_DSP_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(2, |n| n.clamp(1, 8))
}

#[cfg(windows)]
fn raise_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    // SAFETY: current thread pseudo-handle.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

#[cfg(not(windows))]
fn raise_priority() {}

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: AtomicU32,
    completed: AtomicU32,
    reserved: AtomicU32,
    result: AtomicI32,
}

const _: () = {
    assert!(size_of::<Status>() == 16);
    assert!(align_of::<Status>() == 4);
    assert!(std::mem::offset_of!(Status, submitted) == 0);
    assert!(std::mem::offset_of!(Status, completed) == 4);
    assert!(std::mem::offset_of!(Status, reserved) == 8);
    assert!(std::mem::offset_of!(Status, result) == 12);
};

/// Returns whether half-open byte ranges `[a_start, a_end)` and
/// `[b_start, b_end)` overlap.
fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

pub struct Stream {
    dsp: *mut Dsp,
    id: u32,
    frames: u32,
    channels: u32,
    /// Serializes ticket assignment and submission order across concurrent callers.
    submit: Mutex<u32>,
    status: Box<Status>,
    /// Whether this stream has an active convolver.
    has_convolver: bool,
    /// Commands run on worker threads ([`asynchronous`]: convolved streams).
    asynchronous: bool,
    /// Commands submitted to worker threads and not yet completed.
    in_flight: AtomicU32,
    /// Active output byte ranges `(ticket, start, end)` for in-flight async
    /// jobs on this stream so a late in-place submission waits instead of aliasing.
    active_outputs: Mutex<Vec<(u32, usize, usize)>>,
    /// Set for a stream whose convolution is computed; accessed in FIFO order.
    convolver: Mutex<Option<convolve::Convolver>>,
    /// Reusable input copy buffers (avoids per-block heap allocations and
    /// prevents aliasing when `command.input == command.output`).
    spare: Mutex<Vec<Vec<f32>>>,
}

/// One submitted DSP block.
struct Job {
    stream: *const Stream,
    /// Copy of the input block (`None` when silence / no convolver).
    input: Option<Vec<f32>>,
    gains: [f32; 2],
    output: *mut f32,
    ticket: u32,
}

// SAFETY: `XDspDeactivate` waits for `stream.in_flight` to reach 0 before
// freeing `Stream`; the output buffer belongs to the title until `completed` reaches `ticket`.
unsafe impl Send for Job {}

/// Bounded worker thread pool with deterministic per-stream sharding.
struct WorkerPool {
    senders: Vec<Mutex<Option<SyncSender<Job>>>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl WorkerPool {
    fn new(count: usize, queue_capacity: usize) -> Self {
        let count = count.max(1);
        let queue_capacity = queue_capacity.max(1);
        let mut senders = Vec::with_capacity(count);
        let mut handles = Vec::with_capacity(count);
        for i in 0..count {
            let (tx, rx) = sync_channel::<Job>(queue_capacity);
            let handle = std::thread::Builder::new()
                .name(format!("darner-dsp-{i}"))
                .spawn(move || {
                    raise_priority();
                    while let Ok(job) = rx.recv() {
                        run_job(job);
                    }
                })
                .expect("audio DSP thread");
            senders.push(Mutex::new(Some(tx)));
            handles.push(handle);
        }
        Self {
            senders,
            handles: Mutex::new(handles),
        }
    }

    fn submit(&self, stream_id: usize, job: Job) -> Result<(), Job> {
        let tx = {
            let guard = self.senders[stream_id % self.senders.len()]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let Some(tx) = tx else {
            return Err(job);
        };
        tx.send(job).map_err(|e| e.0)
    }

    fn shutdown(&self) {
        for slot in &self.senders {
            slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        let handles = {
            let mut guard = self.handles.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn workers() -> &'static WorkerPool {
    static WORKERS: OnceLock<WorkerPool> = OnceLock::new();
    WORKERS.get_or_init(|| WorkerPool::new(threads(), WORKER_QUEUE_CAPACITY))
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::info!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let (ir, ir_floats) = (desc.ir, desc.ir_floats);
    let convolver = if convolve_on() && kind == CONVOLUTION && channels == 1 && frames == 0x400 && !ir.is_null() {
        // SAFETY: the title's description says the impulse response holds this many floats.
        convolve::Convolver::new(unsafe { std::slice::from_raw_parts(ir, ir_floats as usize) })
    } else {
        None
    };
    tracing::debug!(
        kind,
        options,
        frames,
        channels,
        ir_floats,
        computed = convolver.is_some(),
        "audio DSP stream activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let has_convolver = convolver.is_some();
    let id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
    let samples = (desc.frames * desc.channels) as usize;
    let spare = if has_convolver {
        vec![vec![0.0f32; samples]]
    } else {
        Vec::new()
    };
    let new = Box::new(Stream {
        dsp,
        id,
        frames: desc.frames,
        channels: desc.channels,
        submit: Mutex::new(0),
        status: Box::new(Status {
            submitted: AtomicU32::new(0),
            completed: AtomicU32::new(0),
            reserved: AtomicU32::new(0),
            result: AtomicI32::new(S_OK),
        }),
        has_convolver,
        asynchronous: has_convolver && asynchronous(),
        in_flight: AtomicU32::new(0),
        active_outputs: Mutex::new(Vec::new()),
        convolver: Mutex::new(convolver),
        spare: Mutex::new(spare),
    });
    let raw = Box::into_raw(new);
    // SAFETY: checked non-null; `raw` stays heap-allocated until
    // `XDspDeactivate`, and `status` is derived from `raw` after releasing
    // `Box` ownership so concurrent reads never alias a unique borrow.
    unsafe {
        status.write(std::ptr::from_ref(&*(*raw).status));
        stream.write(raw);
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let in_flight = unsafe { &(*stream).in_flight };
    let since = std::time::Instant::now();
    let mut spins = 0u32;
    while in_flight.load(Ordering::Acquire) != 0 {
        if since.elapsed() > std::time::Duration::from_secs(5) {
            tracing::warn!(
                "audio DSP: stream commands still running after 5 s; keeping stream allocation"
            );
            return S_OK;
        }
        spins = spins.saturating_add(1);
        if spins <= 64 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }
    // SAFETY: as above; no command for this stream is in flight anymore.
    let stream = unsafe { Box::from_raw(stream) };
    if stream.has_convolver {
        tracing::debug!(
            stream = stream.id,
            on_worker_threads = stream.asynchronous,
            late_commands_all_streams = LATE.load(Ordering::Relaxed),
            "audio DSP stream deactivated"
        );
    }
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// `XDspCommand`'s scales: frame `i` of the block is multiplied by
/// `begin + i * (end - begin) / frames` (both 1.0: unchanged).
fn ramp(output: &mut [f32], frames: u32, channels: u32, [begin, end]: [f32; 2]) {
    if (begin, end) == (1.0, 1.0) || frames == 0 {
        return;
    }
    let step = (end - begin) / frames as f32;
    let channels = channels.max(1) as usize;
    for (i, frame) in output.chunks_mut(channels).enumerate() {
        let scale = begin + i as f32 * step;
        frame.iter_mut().for_each(|s| *s *= scale);
    }
}

/// Submits one block of work: computed convolution streams run on worker
/// threads ([`asynchronous`]) and complete there; non-convolved streams
/// zero-fill their output and complete synchronously at once.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command; a shared
    // borrow avoids aliasing the `Status` block polled on other threads.
    let (s, command) = unsafe { (&*stream, &*command) };
    let mut submit = s.submit.lock().unwrap_or_else(|e| e.into_inner());
    let next = submit.wrapping_add(1);
    *submit = next;
    let samples = (s.frames * s.channels) as usize;
    let byte_len = samples * std::mem::size_of::<f32>();
    let input = if s.has_convolver && !command.output.is_null() && !command.input.is_null() {
        if s.asynchronous && s.in_flight.load(Ordering::Acquire) != 0 {
            let in_start = command.input as usize;
            let in_end = in_start.saturating_add(byte_len);
            let mut spins = 0u32;
            loop {
                let overlaps = {
                    let active = s.active_outputs.lock().unwrap_or_else(|e| e.into_inner());
                    active
                        .iter()
                        .any(|&(_, out_start, out_end)| ranges_overlap(in_start, in_end, out_start, out_end))
                };
                if !overlaps {
                    break;
                }
                spins = spins.saturating_add(1);
                if spins <= 64 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_micros(50));
                }
            }
        }
        // SAFETY: the title's input buffer holds one block of the stream and
        // does not overlap any in-flight worker output buffer; copy now so
        // in-place convolution (`input == output`) never aliases.
        let raw_in = unsafe { std::slice::from_raw_parts(command.input, samples) };
        let mut block = s
            .spare
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        block.resize(samples, 0.0);
        block.copy_from_slice(raw_in);
        Some(block)
    } else {
        None
    };
    let job = Job {
        stream: s,
        input,
        gains: command.gains,
        output: command.output,
        ticket: next,
    };
    s.status.submitted.store(next, Ordering::Release);
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    if s.asynchronous {
        if !command.output.is_null() {
            let out_start = command.output as usize;
            let out_end = out_start.saturating_add(byte_len);
            s.active_outputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((next, out_start, out_end));
        }
        if s.in_flight.fetch_add(1, Ordering::AcqRel) != 0 {
            let late = LATE.fetch_add(1, Ordering::Relaxed);
            if late < 5 {
                tracing::warn!(
                    ticket = next,
                    "audio DSP: block submitted while previous block still runs on worker threads"
                );
            }
        }
        if let Err(job) = workers().submit(s.id as usize, job) {
            run_job(job);
        }
    } else {
        run_job(job);
    }
    drop(submit);
    S_OK
}

/// Runs one DSP block with panic isolation and publishes completion with a
/// `Release` fence before writing `status.completed`.
fn run_job(job: Job) {
    let Job {
        stream,
        input,
        gains,
        output,
        ticket,
    } = job;
    // SAFETY: `XDspDeactivate` waits for `in_flight == 0` before freeing `Stream`.
    let s = unsafe { &*stream };
    let samples = (s.frames * s.channels) as usize;
    let mut job_result = S_OK;
    let exec = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !output.is_null() {
            if let Some(inp) = input.as_deref() {
                let mut guard = s.convolver.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(convolver) = guard.as_mut() {
                    // SAFETY: the title's output buffer holds one block of the stream.
                    let out = unsafe { std::slice::from_raw_parts_mut(output, samples) };
                    convolver.process(inp, out, gain());
                    ramp(out, s.frames, s.channels, gains);
                } else {
                    // SAFETY: the title's output buffer holds one block of the stream.
                    unsafe { std::ptr::write_bytes(output, 0, samples) };
                }
            } else {
                // SAFETY: the title's output buffer holds one block of the stream.
                unsafe { std::ptr::write_bytes(output, 0, samples) };
            }
        }
    }));
    if exec.is_err() {
        tracing::error!(stream = s.id, ticket, "audio DSP: panic while processing block");
        if !output.is_null() {
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(output, 0, samples) };
        }
        job_result = E_FAIL;
    }
    if s.asynchronous && !output.is_null() {
        let mut active = s.active_outputs.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|&(t, _, _)| t != ticket);
    }
    if let Some(block) = input {
        let mut spare = s.spare.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < MAX_SPARE_BUFFERS {
            spare.push(block);
        }
    }
    s.status.result.store(job_result, Ordering::Relaxed);
    s.status.completed.store(ticket, Ordering::Release);
    if s.asynchronous {
        s.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        let ir = vec![0f32; 0x800];
        // Stereo convolution with option 2, as the title asks for.
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut output = vec![1f32; 0x800];
        let input = vec![0.5f32; 0x800];
        let command = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        // SAFETY: the stream's status block.
        let (completed, result) = unsafe {
            (
                (*status).completed.load(Ordering::Acquire),
                (*status).result.load(Ordering::Acquire),
            )
        };
        assert_eq!((completed, result), (ticket, S_OK));
        assert!(output.iter().all(|&s| s == 0.0));
        assert_eq!(XDspDeactivate(stream), S_OK);

        // Mono streams refuse stereo options; transforms are mono only.
        let bad = StreamDesc {
            channels: 1,
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &bad, &mut status, &mut stream),
            E_INVALIDARG
        );
        let transform = StreamDesc {
            kind: 2,
            options: 0,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &transform, &mut status, &mut stream),
            S_OK
        );
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn a_mono_convolution_is_computed() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(XDspConnectWithMaximumStreamLimit(base.as_mut_ptr().cast(), 0x10_0000, 24, 0x80, 1, &mut dsp), S_OK);
        // a response of one sample, 0.5, two samples late
        let ir = convolve::layout(&[0.0, 0.0, 0.5]);
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x400,
            channels: 1,
            ir_floats: ir.len() as u32,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let input: Vec<f32> = (0..0x400).map(|i| (i % 7) as f32 / 7.0).collect();
        let mut output = vec![0f32; 0x400];
        let command = Command { gains: [1.0, 1.0], input: input.as_ptr(), output: output.as_mut_ptr(), reserved: 0 };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        for n in 2..0x400 {
            let want = input[n - 2] * 0.5 * gain();
            assert!((output[n] - want).abs() < 1e-4, "sample {n}: {} vs {want}", output[n]);
        }
        // A scale from 1.0 down to 0.0 across the next block.
        let command = Command { gains: [1.0, 0.0], ..command };
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        for n in 0..0x400 {
            let earlier = if n < 2 { input[0x400 - 2 + n] } else { input[n - 2] };
            let want = earlier * 0.5 * gain() * (1.0 - n as f32 / 0x400 as f32);
            // The FFT leaves noise of about 1e-4 across the block boundary.
            assert!((output[n] - want).abs() < 1e-3, "sample {n}: {} vs {want}", output[n]);
        }
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn concurrent_submit_commands_issue_unique_monotonic_tickets() {
        use std::sync::Barrier;

        const THREADS: usize = 8;
        const ITERS: usize = 4_000;
        const TOTAL: u32 = (THREADS * ITERS) as u32;

        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let desc = StreamDesc {
            kind: 2,
            options: 0,
            frames: 0x200,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);

        let stream_addr = stream as usize;
        let start = Barrier::new(THREADS);
        let mut all_tickets = Vec::with_capacity(TOTAL as usize);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let start = &start;
                handles.push(scope.spawn(move || {
                    let command = Command {
                        gains: [1.0, 1.0],
                        input: std::ptr::null(),
                        output: std::ptr::null_mut(),
                        reserved: 0,
                    };
                    let mut tickets = Vec::with_capacity(ITERS);
                    start.wait();
                    for _ in 0..ITERS {
                        let mut ticket = 0;
                        let hr =
                            XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket);
                        assert_eq!(hr, S_OK);
                        tickets.push(ticket);
                    }
                    tickets
                }));
            }
            for h in handles {
                all_tickets.extend(h.join().unwrap());
            }
        });

        // SAFETY: `status` stays alive until `XDspDeactivate` below.
        let status = unsafe { &*status };
        assert_eq!(status.submitted.load(Ordering::Acquire), TOTAL);
        assert_eq!(status.completed.load(Ordering::Acquire), TOTAL);
        assert_eq!(status.result.load(Ordering::Acquire), S_OK);

        all_tickets.sort_unstable();
        let expected: Vec<u32> = (1..=TOTAL).collect();
        assert_eq!(all_tickets, expected);

        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn status_poller_observes_monotonic_completion_and_zeroed_output() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        const SUBMITTERS: usize = 4;
        const ITERS: usize = 2_000;
        const TOTAL: u32 = (SUBMITTERS * ITERS) as u32;
        const FRAMES: usize = 0x200;

        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let desc = StreamDesc {
            kind: 2,
            options: 0,
            frames: FRAMES as u32,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
        };

        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let stream_addr = stream as usize;
        let status_addr = status as usize;
        let start = Barrier::new(SUBMITTERS + 1);
        let finished = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let start_ref = &start;
            let finished_ref = &finished;
            let poller = scope.spawn(move || {
                // SAFETY: `status` stays alive until `XDspDeactivate` after this scope joins.
                let status = unsafe { &*(status_addr as *const Status) };
                let mut prev = 0u32;
                start_ref.wait();
                loop {
                    let c = status.completed.load(Ordering::Acquire);
                    let r = status.result.load(Ordering::Relaxed);
                    let s = status.submitted.load(Ordering::Acquire);
                    assert!(c >= prev, "completed regressed from {prev} to {c}");
                    assert!(s >= c, "completed {c} exceeded submitted {s}");
                    assert_eq!(r, S_OK);
                    prev = c;
                    if finished_ref.load(Ordering::Acquire) == SUBMITTERS {
                        let c = status.completed.load(Ordering::Acquire);
                        let s = status.submitted.load(Ordering::Acquire);
                        assert!(c >= prev, "completed regressed from {prev} to {c}");
                        assert_eq!(c, TOTAL, "lost completed tickets");
                        assert_eq!(s, TOTAL, "lost submitted tickets");
                        break;
                    }
                    std::hint::spin_loop();
                }
            });
            for _ in 0..SUBMITTERS {
                let start_ref = &start;
                let finished_ref = &finished;
                scope.spawn(move || {
                    let mut output = vec![1.0f32; FRAMES];
                    start_ref.wait();
                    for _ in 0..ITERS {
                        output.fill(1.0);
                        let command = Command {
                            gains: [1.0, 1.0],
                            input: std::ptr::null(),
                            output: output.as_mut_ptr(),
                            reserved: 0,
                        };
                        let mut ticket = 0;
                        assert_eq!(
                            XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket),
                            S_OK
                        );
                        assert!(output.iter().all(|&s| s == 0.0));
                    }
                    finished_ref.fetch_add(1, Ordering::Release);
                });
            }
            poller.join().unwrap();
        });
        assert_eq!(XDspDeactivate(stream), S_OK);

        const BLOCKS: usize = 256;
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut buffers: Vec<Vec<f32>> = (0..BLOCKS).map(|_| vec![1.0f32; FRAMES]).collect();
        let ptrs: Vec<usize> = buffers
            .iter_mut()
            .map(|b| b.as_mut_ptr() as usize)
            .collect();
        let stream_addr = stream as usize;
        let status_addr = status as usize;
        let pair_start = Barrier::new(2);
        std::thread::scope(|scope| {
            let pair_start = &pair_start;
            let ptrs = &ptrs;
            let submitter = scope.spawn(move || {
                pair_start.wait();
                for (i, &buf) in ptrs.iter().enumerate() {
                    let command = Command {
                        gains: [1.0, 1.0],
                        input: std::ptr::null(),
                        output: buf as *mut f32,
                        reserved: 0,
                    };
                    let mut ticket = 0;
                    assert_eq!(
                        XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket),
                        S_OK
                    );
                    assert_eq!(ticket, (i + 1) as u32);
                }
            });
            // SAFETY: `status` stays alive until `XDspDeactivate` after this scope joins.
            let status = unsafe { &*(status_addr as *const Status) };
            pair_start.wait();
            let mut checked = 0u32;
            while checked < BLOCKS as u32 {
                let c = status.completed.load(Ordering::Acquire);
                assert!(c >= checked, "completed regressed from {checked} to {c}");
                assert_eq!(status.result.load(Ordering::Relaxed), S_OK);
                while checked < c {
                    let idx = checked as usize;
                    // SAFETY: submitter stopped writing `buffers[idx]` before publishing `c`.
                    let slice =
                        unsafe { std::slice::from_raw_parts(ptrs[idx] as *const f32, FRAMES) };
                    assert!(
                        slice.iter().all(|&s| s == 0.0),
                        "ticket {} output not zeroed when completed reached {c}",
                        idx + 1
                    );
                    checked += 1;
                }
                std::hint::spin_loop();
            }
            submitter.join().unwrap();
        });
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn status_abi_layout_and_ticket_wraparound() {
        assert_eq!(size_of::<Status>(), 16);
        assert_eq!(align_of::<Status>(), 4);
        assert_eq!(std::mem::offset_of!(Status, submitted), 0);
        assert_eq!(std::mem::offset_of!(Status, completed), 4);
        assert_eq!(std::mem::offset_of!(Status, reserved), 8);
        assert_eq!(std::mem::offset_of!(Status, result), 12);

        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let desc = StreamDesc {
            kind: 2,
            options: 0,
            frames: 0x200,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        // SAFETY: our active stream, no other thread accesses it here.
        *unsafe { &*stream }.submit.lock().unwrap() = u32::MAX - 1;
        let command = Command {
            gains: [1.0, 1.0],
            input: std::ptr::null(),
            output: std::ptr::null_mut(),
            reserved: 0,
        };
        // SAFETY: `status` stays alive until `XDspDeactivate` below.
        let status = unsafe { &*status };
        for expected in [u32::MAX, 0, 1] {
            let mut ticket = 123;
            assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
            assert_eq!(ticket, expected);
            assert_eq!(status.submitted.load(Ordering::Acquire), expected);
            assert_eq!(status.completed.load(Ordering::Acquire), expected);
            assert_eq!(status.result.load(Ordering::Acquire), S_OK);
        }
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn async_convolution_offloads_and_publishes_completed_tickets() {
        assert!(async_enabled_from(None, None));
        assert!(!async_enabled_from(Some("0"), None));
        assert!(!async_enabled_from(None, Some("0")));

        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(base.as_mut_ptr().cast(), 0x10_0000, 24, 0x80, 2, &mut dsp),
            S_OK
        );
        let ir = convolve::layout(&[1.0]);
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x400,
            channels: 1,
            ir_floats: ir.len() as u32,
            ir: ir.as_ptr(),
        };
        let mut status_ptr = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        assert_eq!(XDspActivate(dsp, &desc, &mut status_ptr, &mut stream), S_OK);
        unsafe { (*stream).asynchronous = true };

        let input = vec![0.5f32; 1024];
        let mut output = vec![0.0f32; 1024];
        let cmd = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
        assert_eq!(ticket, 1);
        let status = unsafe { &*status_ptr };
        let started = std::time::Instant::now();
        while status.completed.load(Ordering::Acquire) < 1 && started.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::yield_now();
        }
        assert_eq!(status.completed.load(Ordering::Acquire), 1);
        assert_eq!(status.result.load(Ordering::Acquire), S_OK);
        assert!(output[0].abs() > 0.1, "expected convolved impulse output, got {}", output[0]);
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}

/// Sizes and offsets as the console lays them out.
#[cfg(test)]
mod abi {
    use super::*;

    #[test]
    fn layouts_match_the_console() {
        assert_layout!(StreamDesc, 28, {
            kind: 0, options: 4, frames: 8, channels: 12, ir_floats: 16, ir: 20,
        });
        assert_layout!(Status, 16, { submitted: 0, completed: 4, reserved: 8, result: 12 });
        assert_layout!(Command, 32, { gains: 0, input: 8, output: 16, reserved: 24 });
    }
}
