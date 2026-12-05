use crate::dsp::{Chain, LIMITER_LOOKAHEAD_FRAMES, Meters, Params};
use std::collections::VecDeque;
use std::error::Error;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wasapi::{AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat, initialize_mta};
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows::Win32::Foundation::{CloseHandle, UNICODE_STRING, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::core::Owned;

const RATE: usize = 48_000;
/// -50 dBFS. A processed block whose peak stays under it takes a cut of several milliseconds
/// unheard: speech pauses and a closed gate sit far below it, and a word does not.
const QUIET_PEAK: f32 = 0.003_16;

#[derive(Clone, Debug, PartialEq)]
pub enum EngineStatus {
    Idle,
    Starting,
    Running { sample_rate: u32, timing: DeviceTiming },
    Retrying { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeviceTiming {
    pub capture_period_ms: f32,
    pub capture_stream_ms: f32,
    pub render_stream_ms: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatencyBreakdown {
    pub capture_period_ms: f32,
    pub buffer_ms: f32,
    pub margin_ms: f32,
    pub engine_phase_ms: f32,
    pub limiter_ms: f32,
    pub device_ms: f32,
}

impl LatencyBreakdown {
    pub fn total_ms(&self) -> f32 {
        self.capture_period_ms + self.buffer_ms + self.margin_ms + self.engine_phase_ms + self.limiter_ms + self.device_ms
    }
}

pub const LIMITER_MS: f32 = (LIMITER_LOOKAHEAD_FRAMES - 1) as f32 * 1000.0 / RATE as f32;

/// A sample waits one capture period for the event, then sits behind the held render padding.
/// The wait for the next engine pull ranges over one period with the phase between the two
/// devices, half a period on average. The limiter's delay line is always in the path.
pub fn predicted_latency(buffer_ms: u32, timing: Option<&DeviceTiming>) -> LatencyBreakdown {
    let capture_period_ms = timing.map_or(10.0, |t| t.capture_period_ms);
    LatencyBreakdown {
        capture_period_ms,
        buffer_ms: buffer_ms as f32,
        margin_ms: 2.0 * DriftControl::MARGIN * 1000.0 / RATE as f32,
        engine_phase_ms: capture_period_ms / 2.0,
        limiter_ms: LIMITER_MS,
        device_ms: timing.map_or(0.0, |t| t.render_stream_ms),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Correction {
    None,
    Repeat(usize),
    Drop(usize),
}

/// Holds the app's latency steady while the cable and the output device run on separate clocks.
///
/// The render engine takes one 10 ms period at a time, and a cable may deliver 20 or 30 ms per
/// wake, so the padding seen at a wake jumps by a period or a block whenever a pull moves across
/// the wake. The latency measured from the device clocks does not jump, so it is the held
/// quantity, and the padding only sets the reference, the start fill, and the overflow limit.
///
/// A wake's need is `latency - padding`: the packet's age plus the output device's own lag. The
/// reference is `offset + hold()`, where the offset is the need of the wake with the lowest
/// padding, short of two outliers, learnt over 50 wakes. Where the render pulls fall relative to
/// the wakes moves every need by up to one period, slowly with clock drift, so a learnt offset is
/// held through changes of up to one period. A larger change, or a sudden drop of the latency,
/// which is a source restarting its stream and skipping a packet, starts a new learning window.
/// A change of the reference is applied in one step on a quiet block, where the cut cannot be
/// heard, and one frame per wake otherwise.
pub struct DriftControl {
    target: f32,
    /// Need of the last `WINDOW` wakes, the oldest overwritten first.
    needs: [f32; Self::WINDOW],
    /// Wakes since the learning window started.
    wakes: usize,
    offset: f32,
    /// This wake's latency after its correction, which the next wake should read.
    expected: Option<f32>,
    /// Moving average of the latency, 1 s time constant, shifted at once by each correction and
    /// restarted at a jump.
    avg: f32,
}

impl DriftControl {
    /// Half a second at one wake per 10 ms capture period.
    const WINDOW: usize = 50;
    /// The largest needs ignored in the window, so a late wake or a few old packets move nothing.
    const OUTLIERS: usize = 2;
    const MARGIN: f32 = 48.0;
    /// One render engine period.
    const PERIOD: f32 = 480.0;
    /// Half a period below the reference means the output ran dry or the start fill fell short.
    const DRY: f32 = 240.0;
    /// Three quarters of a period. A skipped packet or a stall of the source moves the latency
    /// between two wakes by 10 ms or more, and one wake's clock reading strayed up to 5.2 ms.
    const JUMP: f32 = 360.0;

    /// Lowest padding at a wake to hold: the target, one margin for 1 ms of wake jitter, and one
    /// for the deadband.
    fn hold(&self) -> f32 {
        self.target + 2.0 * Self::MARGIN
    }

    pub fn new(target_frames: u32) -> Self {
        let target = target_frames as f32;
        Self { target, needs: [0.0; Self::WINDOW], wakes: 0, offset: 0.0, expected: None, avg: 0.0 }
    }

    /// Adds this wake's need to the window and returns the offset: the largest need in the window
    /// short of the outliers while it fills, and after that the same until the window's value
    /// rises above it by more than one period, or falls below it by more than one period and a
    /// margin, as when old packets from the start of the stream leave the window.
    fn learn(&mut self, need: f32) -> f32 {
        self.needs[self.wakes % Self::WINDOW] = need;
        self.wakes += 1;
        let n = self.wakes.min(Self::WINDOW);
        let mut top = [f32::NEG_INFINITY; Self::OUTLIERS + 1];
        for &v in &self.needs[..n] {
            let mut i = top.len();
            while i > 0 && v > top[i - 1] {
                i -= 1;
            }
            if i < top.len() {
                top.copy_within(i..Self::OUTLIERS, i + 1);
                top[i] = v;
            }
        }
        let high = top[Self::OUTLIERS.min((n - 1) / 2)];
        if self.wakes <= Self::WINDOW
            || high > self.offset + Self::PERIOD
            || high < self.offset - Self::PERIOD - Self::MARGIN
        {
            self.offset = high;
        }
        self.offset
    }

    /// `latency` is the time in frames from the capture of this block's first frame to its
    /// playback, before this correction, or `None` when the device clocks gave no reading.
    /// `quiet` says that the processed block is too quiet for a cut in it to be heard.
    pub fn on_wake(
        &mut self,
        padding: u32,
        latency: Option<f32>,
        pending: usize,
        capacity: u32,
        quiet: bool,
    ) -> Correction {
        let excess = (padding as usize + pending).saturating_sub(capacity as usize);
        let pad = padding as f32;
        let Some(l) = latency else {
            self.expected = None;
            return if excess > 0 {
                Correction::Drop(excess)
            } else if pad < Self::MARGIN {
                Correction::Repeat((self.hold() - pad) as usize)
            } else {
                Correction::None
            };
        };
        // A drop of the latency is a skipped packet, which also moves the need.
        let jump = self.expected.map_or(f32::INFINITY, |e| l - e);
        if jump < -Self::JUMP {
            self.wakes = 0;
        }
        let need = l - pad;
        let mut offset = self.learn(need);
        if pad < Self::MARGIN && need > offset {
            // The output ran dry at this wake, so its need is no outlier, and the guard below
            // refills the padding at once.
            self.offset = need;
            offset = need;
        }
        let r = offset + self.hold();
        let dry = l < r - Self::DRY;
        // A jump, or the guard acting on this wake's latency, restarts the average from it
        // rather than leaving it a second behind what the corrections act on.
        self.avg = if dry || jump.abs() > Self::JUMP { l } else { self.avg + (l - self.avg) * 0.01 };
        let learnt = self.wakes >= Self::WINDOW;
        let off = self.avg - r;
        // While learning, the offset may still rise by up to a period, so a quiet block only takes
        // a larger error, such as the latency a stall of the source added.
        let band = if learnt { 2.0 * Self::MARGIN } else { Self::PERIOD };
        let c = if excess > 0 {
            Correction::Drop(excess)
        } else if dry {
            Correction::Repeat((r - l) as usize)
        } else if quiet && off.abs() > band {
            if off < 0.0 { Correction::Repeat(-off as usize) } else { Correction::Drop((off as usize).min(pending)) }
        } else if learnt && off > Self::MARGIN {
            // ponytail: drift during sound is corrected by repeating or dropping single frames,
            // which can click. Adaptive resampling between the two clocks is the upgrade if one
            // is heard.
            Correction::Drop(1)
        } else if learnt && off < -Self::MARGIN {
            Correction::Repeat(1)
        } else {
            Correction::None
        };
        self.avg += shift(c);
        self.expected = Some(l + shift(c));
        c
    }
}

/// Frames a correction adds to the latency.
fn shift(c: Correction) -> f32 {
    match c {
        Correction::Repeat(n) => n as f32,
        Correction::Drop(n) => -(n as f32),
        Correction::None => 0.0,
    }
}

/// True when both names are the two ends of one VB-Cable, such as
/// "CABLE-C Output (VB-Audio Cable C)" and "CABLE-C Input (VB-Audio Cable C)".
pub fn same_cable(input_name: &str, output_name: &str) -> bool {
    fn bracket(s: &str) -> Option<&str> {
        s.split_once('(')?.1.split_once(')').map(|(b, _)| b)
    }
    input_name.starts_with("CABLE")
        && output_name.starts_with("CABLE")
        && bracket(input_name).is_some_and(|b| Some(b) == bracket(output_name))
}

/// Whether VB-Audio's base VB-CABLE is installed, from its playback device "CABLE Input
/// (VB-Audio Virtual Cable)". The A+B and C+D packs name theirs "(VB-Audio Cable A)" and so on.
pub fn has_vb_cable(outputs: &[DeviceInfo]) -> bool {
    outputs.iter().any(|d| d.name.ends_with("(VB-Audio Virtual Cable)"))
}

/// Peaks and gain reduction are non-negative, so their f32 bits order like the values and
/// `fetch_max` keeps the loudest block until the UI takes it.
#[derive(Default)]
pub struct MeterAtomics {
    in_peak: AtomicU32,
    out_peak: AtomicU32,
    gain_reduction_db: AtomicU32,
    gate_open: AtomicBool,
    /// Bits of the measured latency in ms, 0 while there is no measurement.
    latency_ms: AtomicU32,
}

impl MeterAtomics {
    fn store(&self, m: &Meters) {
        self.in_peak.fetch_max(m.in_peak.to_bits(), Ordering::Relaxed);
        self.out_peak.fetch_max(m.out_peak.to_bits(), Ordering::Relaxed);
        self.gain_reduction_db.fetch_max(m.gain_reduction_db.max(0.0).to_bits(), Ordering::Relaxed);
        self.gate_open.store(m.gate_open, Ordering::Relaxed);
    }

    pub fn take(&self) -> Meters {
        let f = |a: &AtomicU32| f32::from_bits(a.swap(0, Ordering::Relaxed));
        Meters {
            in_peak: f(&self.in_peak),
            out_peak: f(&self.out_peak),
            gain_reduction_db: f(&self.gain_reduction_db),
            gate_open: self.gate_open.load(Ordering::Relaxed),
        }
    }

    fn set_latency_ms(&self, ms: Option<f32>) {
        self.latency_ms.store(ms.map_or(0, f32::to_bits), Ordering::Relaxed);
    }

    /// The app's own latency, measured from the device clocks, as a 1 s moving average.
    pub fn latency_ms(&self) -> Option<f32> {
        Some(f32::from_bits(self.latency_ms.load(Ordering::Relaxed))).filter(|&ms| ms > 0.0)
    }
}

pub struct Shared {
    pub params: Mutex<Params>,
    pub status: Mutex<EngineStatus>,
    pub meters: MeterAtomics,
}

impl Shared {
    pub fn new(params: Params) -> Self {
        Self { params: Mutex::new(params), status: Mutex::new(EngineStatus::Idle), meters: MeterAtomics::default() }
    }

    fn set_status(&self, s: EngineStatus) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

/// The eframe UI thread is an STA, so enumeration runs on its own MTA thread.
fn on_mta_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    thread::spawn(move || {
        let _ = initialize_mta();
        f()
    })
    .join()
    .ok()
}

fn list(dir: Direction) -> Vec<DeviceInfo> {
    let Ok(coll) = DeviceEnumerator::new().and_then(|e| e.get_device_collection(dir)) else {
        return Vec::new();
    };
    (&coll)
        .into_iter()
        .flatten()
        .filter_map(|d| Some(DeviceInfo { id: d.get_id().ok()?, name: d.get_friendlyname().ok()? }))
        .collect()
}

/// (capture, render)
pub fn list_devices() -> (Vec<DeviceInfo>, Vec<DeviceInfo>) {
    on_mta_thread(|| (list(Direction::Capture), list(Direction::Render))).unwrap_or_default()
}

pub fn default_render_id() -> Option<String> {
    on_mta_thread(|| DeviceEnumerator::new().ok()?.get_default_device(Direction::Render).ok()?.get_id().ok())
        .flatten()
}

/// The PID of the renderer that runs Discord's voice engine. Discord also runs an audio helper
/// process that plays the interface sounds (pings, mute clicks) to the default device, and
/// capturing the whole tree would process those too and play them a second time.
fn voice_pid(exe: &str) -> Option<u32> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut procs = Vec::new();
    let mut more = unsafe { Process32FirstW(snap, &mut e) }.is_ok();
    while more {
        let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
        if String::from_utf16_lossy(&e.szExeFile[..n]).eq_ignore_ascii_case(exe) {
            procs.push((e.th32ProcessID, e.th32ParentProcessID));
        }
        more = unsafe { Process32NextW(snap, &mut e) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snap) };
    pick_renderer(&procs, command_line)
}

/// Among `(pid, parent)` pairs of one exe, the first child of the root (the one whose parent is
/// not that exe) whose command line has `--type=renderer`.
// ponytail: first renderer wins, as Discord runs one; pick by active audio session if that changes.
fn pick_renderer(procs: &[(u32, u32)], command_line: impl Fn(u32) -> Option<String>) -> Option<u32> {
    let root = procs.iter().find(|(_, parent)| !procs.iter().any(|(pid, _)| pid == parent))?.0;
    procs
        .iter()
        .filter(|&&(_, parent)| parent == root)
        .map(|&(pid, _)| pid)
        .find(|&pid| command_line(pid).is_some_and(|c| c.contains("--type=renderer")))
}

fn command_line(pid: u32) -> Option<String> {
    let h = unsafe { Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?) };
    // A UNICODE_STRING header and up to 32767 UTF-16 units; u64 keeps the header aligned.
    let mut buf = vec![0u64; 8200];
    let mut len = 0;
    unsafe {
        NtQueryInformationProcess(
            *h,
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut len,
        )
    }
    .ok()
    .ok()?;
    let s = unsafe { &*buf.as_ptr().cast::<UNICODE_STRING>() };
    if s.Buffer.is_null() {
        return None;
    }
    Some(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s.Buffer.0, s.Length as usize / 2) }))
}

/// Sets flush-to-zero and denormals-are-zero for this thread. Filter and envelope states decay
/// into denormal floats in long silence, which the checker measured at 75.8 against 50.1 us per block.
#[allow(deprecated)]
fn flush_denormals_to_zero() {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::{_mm_getcsr, _mm_setcsr};
        _mm_setcsr(_mm_getcsr() | 0x8040);
    }
}

pub struct Engine {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(input_id: String, output_id: String, buffer_ms: u32, shared: Arc<Shared>) -> Engine {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = thread::spawn(move || {
            flush_denormals_to_zero();
            while !flag.load(Ordering::Relaxed) {
                shared.set_status(EngineStatus::Starting);
                match run_stream(&input_id, &output_id, buffer_ms, &shared, &flag) {
                    Ok(()) => break,
                    Err(e) => {
                        shared.set_status(EngineStatus::Retrying { reason: e.to_string() });
                        for _ in 0..20 {
                            if flag.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
            shared.set_status(EngineStatus::Idle);
        });
        Engine { stop, handle: Some(handle) }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_stream(
    input_id: &str,
    output_id: &str,
    buffer_ms: u32,
    shared: &Shared,
    stop: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let _ = initialize_mta();
    let en = DeviceEnumerator::new()?;
    let fmt = WaveFormat::new(32, 32, SampleType::Float, RATE, 2, None);

    // "process:Discord.exe" captures Discord's voice process instead of a capture device.
    // Its loopback stream keeps delivering silence after the process exits, so the exit is
    // watched on a handle and the retry then finds the new voice process.
    let process = match input_id.strip_prefix("process:") {
        Some(exe) => {
            let pid = voice_pid(exe).ok_or_else(|| format!("{exe} is not running"))?;
            Some((exe, pid, unsafe { Owned::new(OpenProcess(PROCESS_SYNCHRONIZE, false, pid)?) }))
        }
        None => None,
    };
    let mut cap = match &process {
        Some((_, pid, _)) => AudioClient::new_application_loopback_client(*pid, true)?,
        None => en.get_device(input_id)?.get_iaudioclient()?,
    };
    // 50 ms of capture buffer only absorbs a late wake-up; every packet is drained on each event.
    cap.initialize_client(
        &fmt,
        Direction::Capture,
        StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 500_000 },
        None,
    )?;
    let mut ren = en.get_device(output_id)?.get_iaudioclient()?;
    ren.initialize_client(
        &fmt,
        Direction::Render,
        StreamMode::PollingShared { autoconvert: true, buffer_duration_hns: 1_000_000 },
        None,
    )?;
    // The readout must never stop audio, so a failed timing query reads as 0 and a missing
    // clock leaves the readout on its estimate. A process loopback client has no device period
    // ("Not implemented"), and its packets come at the engine's 10 ms period.
    let hns_to_ms = |hns: i64| hns as f32 / 10_000.0;
    let timing = DeviceTiming {
        capture_period_ms: cap.get_device_period().map_or(10.0, |(def, _)| hns_to_ms(def)),
        capture_stream_ms: cap.get_stream_latency().map_or(0.0, hns_to_ms),
        render_stream_ms: ren.get_stream_latency().map_or(0.0, hns_to_ms),
    };
    let clock = ren.get_audioclock().ok().and_then(|c| Some((c.get_frequency().ok()? as f64, c)));
    let event = cap.set_get_eventhandle()?;
    let capture = cap.get_audiocaptureclient()?;
    let render = ren.get_audiorenderclient()?;

    // wasapi documents that a process loopback client may report billions of frames (one reported
    // 480 here), so the preallocation is capped and the buffers grow on demand.
    let cap_frames = (cap.get_buffer_size()? as usize).min(RATE / 10);
    let ren_frames = ren.get_buffer_size()? as usize;
    let target = buffer_ms as usize * RATE / 1000;
    let mut raw = vec![0u8; cap_frames * 8];
    let mut block: Vec<[f32; 2]> = Vec::with_capacity(cap_frames);
    let mut pending: VecDeque<[f32; 2]> = VecDeque::with_capacity(ren_frames + target + cap_frames);
    let mut out: Vec<u8> = Vec::with_capacity(ren_frames * 8);

    let mut params = *shared.params.lock().unwrap_or_else(|e| e.into_inner());
    let mut chain = Chain::new(RATE as f32);
    chain.set_params(&params);
    let mut drift = DriftControl::new(target as u32);
    let mut last = [0.0f32; 2];
    let mut written: u64 = 0;
    let mut latency_ms: Option<f32> = None;
    let mut running = false;
    let mut last_data = Instant::now();
    shared.meters.set_latency_ms(None);

    cap.start_stream()?;

    while !stop.load(Ordering::Relaxed) {
        // A timeout falls through, and the drain below then finds no packet.
        let _ = event.wait_for_event(100);
        if let Some((exe, _, h)) = &process
            && unsafe { WaitForSingleObject(**h, 0) } == WAIT_OBJECT_0
        {
            return Err(format!("{exe} exited").into());
        }

        block.clear();
        let mut captured_at = None;
        while let Some(n) = capture.get_next_packet_size()?.filter(|&n| n > 0) {
            let bytes = n as usize * 8;
            if raw.len() < bytes {
                raw.resize(bytes, 0);
            }
            let (frames, info) = capture.read_from_device(&mut raw[..bytes])?;
            if block.is_empty() {
                captured_at = (!info.flags.timestamp_error).then_some(info.timestamp);
            }
            for c in raw[..frames as usize * 8].as_chunks::<8>().0 {
                let l = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                let r = f32::from_le_bytes([c[4], c[5], c[6], c[7]]);
                block.push([l, r]);
            }
        }
        if block.is_empty() {
            // A process that plays nothing is a normal state, so only a device can time out.
            if process.is_none() && last_data.elapsed() > Duration::from_secs(2) {
                return Err("no audio from the input device for 2 s".into());
            }
            continue;
        }
        last_data = Instant::now();

        if let Ok(p) = shared.params.try_lock() {
            params = *p;
        }
        chain.set_params(&params);
        let meters = chain.process(&mut block);
        shared.meters.store(&meters);

        // Frames from the capture of the block's first frame to its playback. Both QPC values are
        // in 100 ns units, and the render position says which stream frame is playing at its QPC.
        let padding = ren.get_current_padding()?;
        let ahead = pending.len();
        let measured = match (&clock, captured_at) {
            (Some((freq, c)), Some(t)) if running => c.get_position().ok().map(|(pos, qpc)| {
                let playing = pos as f64 * RATE as f64 / freq;
                ((qpc as f64 - t as f64) * RATE as f64 / 1e7 + (written + ahead as u64) as f64 - playing) as f32
            }),
            _ => None,
        };
        let held = if clock.is_some() { measured } else { Some(padding as f32 + ahead as f32) };
        let quiet = meters.out_peak < QUIET_PEAK;
        let correction = drift.on_wake(padding, held, ahead + block.len(), ren_frames as u32, quiet);
        if let Correction::Repeat(n) = correction {
            pending.extend(std::iter::repeat_n(pending.back().copied().unwrap_or(last), n));
        }
        pending.extend(block.iter().copied());
        if let Correction::Drop(n) = correction {
            pending.drain(..n.min(pending.len()));
        }

        let n = ren_frames.saturating_sub(padding as usize).min(pending.len());
        out.clear();
        for f in pending.drain(..n) {
            out.extend_from_slice(&f[0].to_le_bytes());
            out.extend_from_slice(&f[1].to_le_bytes());
            last = f;
        }
        render.write_to_device(&out, None)?;
        written += n as u64;

        if let Some(frames) = measured {
            let ms = frames * 1000.0 / RATE as f32 + LIMITER_MS;
            // 1 s moving average, weighted by block length because a cable may deliver 30 ms at once.
            let w = (block.len() as f32 / RATE as f32).min(1.0);
            let avg = latency_ms.map_or(ms, |a| a + (ms - a) * w);
            latency_ms = Some(avg);
            shared.meters.set_latency_ms(latency_ms);
        }
        if !running {
            // Started only once data is queued, so the stream position counts no silence of ours.
            ren.start_stream()?;
            running = true;
            shared.set_status(EngineStatus::Running { sample_rate: RATE as u32, timing });
        }
    }
    let _ = cap.stop_stream();
    let _ = ren.stop_stream();
    shared.meters.set_latency_ms(None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_renderer_skips_the_audio_helper_and_other_trees() {
        // Discord's tree as seen on 2026-12-05: root 10228 with an audio helper and a renderer.
        let procs = [(10228, 51220), (39056, 10228), (43820, 10228), (24588, 10228)];
        let cmd = |pid| {
            Some(match pid {
                39056 => "Discord.exe --type=utility --utility-sub-type=audio.mojom.AudioService",
                43820 => "Discord.exe --type=renderer --user-data-dir=x",
                24588 => "Discord.exe --type=gpu-process",
                _ => "Discord.exe",
            }
            .to_owned())
        };
        assert_eq!(pick_renderer(&procs, cmd), Some(43820));
        assert_eq!(pick_renderer(&procs[..2], cmd), None);
    }

    #[test]
    fn has_vb_cable_needs_the_base_cable() {
        let dev = |name: &str| DeviceInfo { id: String::new(), name: name.to_owned() };
        let packs = [dev("CABLE-A Input (VB-Audio Cable A)"), dev("Speakers (USB Audio)")];
        assert!(!has_vb_cable(&packs));
        assert!(has_vb_cable(&[dev("CABLE Input (VB-Audio Virtual Cable)")]));
    }

    #[test]
    #[ignore = "needs Discord running"]
    fn voice_pid_finds_live_discord_renderer() {
        let pid = voice_pid("Discord.exe").expect("no Discord renderer found");
        assert!(command_line(pid).unwrap().contains("--type=renderer"));
        println!("voice pid {pid}");
    }

    #[test]
    fn command_line_reads_this_process() {
        let own = command_line(std::process::id()).unwrap();
        assert!(own.contains("levellimiting"), "{own}");
    }

    #[test]
    fn same_cable_matches_only_both_ends_of_one_cable() {
        assert!(same_cable("CABLE-C Output (VB-Audio Cable C)", "CABLE-C Input (VB-Audio Cable C)"));
        assert!(!same_cable("CABLE-C Output (VB-Audio Cable C)", "CABLE-D Input (VB-Audio Cable D)"));
        assert!(!same_cable(
            "Voicemeeter Out B1 (VB-Audio Voicemeeter VAIO)",
            "Voicemeeter Input (VB-Audio Voicemeeter VAIO)"
        ));
    }

    struct DriftRun {
        /// Capture time in s and latency in frames after the wake's correction, for each wake with
        /// a latency reading.
        held: Vec<(f64, f32)>,
        /// The counts start after the first 2 s.
        multi_frame_drops: u32,
        guard_fires: u32,
        underruns: u32,
    }

    impl DriftRun {
        /// Largest distance of the held latency from its value at 2 s.
        fn spread_after_2s(&self) -> f32 {
            let mut after = self.held.iter().filter(|h| h.0 > 2.0).map(|h| h.1);
            let first = after.next().unwrap_or(0.0);
            after.fold(0.0, |m, h| m.max((h - first).abs()))
        }
    }

    /// `secs` of capture wakes, one per block of `blocks` frames in turn, each up to 1 ms late,
    /// and a render engine on a clock `ppm` away that takes 480 frames per 10 ms period. Its first
    /// pull comes `phase_ms` after the first write. The first `old.0` blocks are `old.1` ms older
    /// than the rest, as the packets queued before a stream started, and `quiet` marks every
    /// block quiet or none.
    fn simulate(ppm: f64, phase_ms: f64, blocks: &[usize], secs: f64, old: (usize, f64), quiet: bool) -> DriftRun {
        const TARGET: u32 = 480;
        let mut dc = DriftControl::new(TARGET);
        let mut rng: u32 = 0x2468_ace1;
        let mut jitter = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            0.001 * f64::from(rng) / f64::from(u32::MAX)
        };
        let period = 0.01 * (1.0 + ppm * 1e-6);
        let mut next_pull = f64::INFINITY;
        let (mut queue, mut pending) = (0usize, 0usize);
        let mut r = DriftRun { held: Vec::new(), multi_frame_drops: 0, guard_fires: 0, underruns: 0 };
        let mut captured = 0.0;
        let wakes = (secs * 48_000.0) as usize / blocks.iter().sum::<usize>() * blocks.len();
        for (i, &block) in blocks.iter().cycle().take(wakes).enumerate() {
            let block_start = captured - if i < old.0 { old.1 * 1e-3 } else { 0.0 };
            captured += block as f64 / 48_000.0;
            let counted = captured > 2.0;
            let wake = captured + jitter();
            while next_pull <= wake {
                r.underruns += u32::from(counted && queue < 480);
                queue = queue.saturating_sub(480);
                next_pull += period;
            }
            // The engine reaches the block's first frame behind the queued and pending frames,
            // consuming 480 frames per period.
            let latency = next_pull.is_finite().then(|| {
                let play = next_pull + (queue + pending) as f64 * period / 480.0;
                ((play - block_start) * 48_000.0) as f32
            });
            pending += block;
            let c = dc.on_wake(queue as u32, latency, pending, 4800, quiet);
            match c {
                Correction::Repeat(n) => {
                    r.guard_fires += u32::from(counted && n > 1);
                    pending += n;
                }
                Correction::Drop(n) => {
                    r.multi_frame_drops += u32::from(counted && n > 1);
                    pending -= n;
                }
                Correction::None => {}
            }
            if let Some(l) = latency {
                r.held.push((captured, l + shift(c)));
            }
            let w = (4800 - queue).min(pending);
            queue += w;
            pending -= w;
            if next_pull.is_infinite() {
                next_pull = wake + phase_ms * 1e-3;
            }
        }
        r
    }

    #[test]
    fn drift_control_holds_latency_with_single_frames() {
        // 480-frame blocks as DESIGN.md models, and the 960 and 1440-frame blocks CABLE-A delivers.
        // Quiet blocks would show any step of the reference as a correction of many frames.
        for blocks in [&[480][..], &[960, 1440]] {
            for ppm in [-50.0, 0.0, 50.0] {
                for phase_ms in [0.5, 3.0, 9.5] {
                    for quiet in [false, true] {
                        let r = simulate(ppm, phase_ms, blocks, 3600.0, (0, 0.0), quiet);
                        let case = format!("blocks {blocks:?} ppm {ppm:+} phase {phase_ms} ms quiet {quiet}");
                        let spread = r.spread_after_2s();
                        assert!(spread <= 96.0, "{case}: latency moved {spread} frames");
                        assert_eq!(r.multi_frame_drops, 0, "{case}: drops of more than one frame");
                        assert_eq!(r.underruns, 0, "{case}: underruns");
                        if ppm == 0.0 {
                            assert_eq!(r.guard_fires, 0, "{case}: a repeat of more than one frame");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn old_packets_at_the_start_settle_at_the_floor_within_60_wakes() {
        // Three packets 30 ms old, as the process loopback delivered when it started, and six 80 ms
        // old, as CABLE-D delivered. The floor is where the same stream without them settles.
        for blocks in [&[480][..], &[960, 1440]] {
            let floor = simulate(0.0, 3.0, blocks, 5.0, (0, 0.0), true).held.last().unwrap().1;
            for old in [(3, 30.0), (6, 80.0)] {
                let r = simulate(0.0, 3.0, blocks, 5.0, old, true);
                let off = r.held.iter().rposition(|h| (h.1 - floor).abs() > 96.0).map_or(0, |i| i + 1);
                assert!(off <= old.0 + 60, "blocks {blocks:?} old {old:?}: off the floor {floor} until wake {off}");
                assert_eq!(r.underruns, 0, "blocks {blocks:?} old {old:?}: underruns");
            }
        }
    }

    #[test]
    fn large_corrections_wait_for_a_quiet_block() {
        // An output whose need stays put, so each correction moves the padding by its size. The
        // latency starts 21 ms over the reference, as after old packets. At wake 200 the source
        // restarts its stream and skips a packet: the latency drops 8 ms, of which 4 ms come off
        // the padding and leave it 4 ms under the hold. The last 10 wakes of every 100 are quiet.
        let mut dc = DriftControl::new(480);
        let (mut need, mut pad) = (1000.0f32, 1600.0f32);
        let mut large = Vec::new();
        for wake in 0..400 {
            if wake == 200 {
                need -= 192.0;
                pad -= 192.0;
            }
            let quiet = wake % 100 >= 90;
            let c = dc.on_wake(pad as u32, Some(need + pad), 480, 4800, quiet);
            if shift(c).abs() > 1.0 {
                large.push((wake, quiet, c));
            }
            pad += shift(c);
            if wake == 99 || wake == 299 {
                assert!((pad - 576.0).abs() <= 48.0, "padding {pad} at wake {wake}");
            }
        }
        assert!(large.iter().all(|&(_, quiet, _)| quiet), "a large correction on a loud block: {large:?}");
        assert!(matches!(large.first(), Some((90, _, Correction::Drop(_)))), "{large:?}");
        assert!(large.iter().any(|&(w, _, c)| w == 290 && matches!(c, Correction::Repeat(_))), "{large:?}");
    }

    #[test]
    fn a_wake_that_finds_the_output_dry_refills_it_at_once() {
        // The padding sits at the hold, then the need rises 12 ms with the latency in place, as
        // when a source's stream changes, and the next wake finds nothing left in the output.
        let mut dc = DriftControl::new(480);
        let (mut need, mut pad) = (1000.0f32, 576.0f32);
        for _ in 0..100 {
            pad += shift(dc.on_wake(pad as u32, Some(need + pad), 480, 4800, false));
        }
        need += pad;
        let c = dc.on_wake(0, Some(need), 480, 4800, false);
        assert!(matches!(c, Correction::Repeat(n) if n.abs_diff(576) <= 48), "{c:?}");
    }

    #[test]
    fn a_guard_repeat_is_not_taken_back_on_the_next_quiet_block() {
        // At wake 100 the latency and the padding drop 5.6 ms, past the guard but short of a
        // jump, as the process loopback did when its source stopped. Every block is quiet.
        let mut dc = DriftControl::new(480);
        let (need, mut pad) = (1000.0f32, 576.0f32);
        let mut large = Vec::new();
        for wake in 0..200 {
            if wake == 100 {
                pad -= 270.0;
            }
            let c = dc.on_wake(pad as u32, Some(need + pad), 480, 4800, true);
            if shift(c).abs() > 1.0 && wake > 50 {
                large.push((wake, c));
            }
            pad += shift(c);
        }
        assert!(matches!(large[..], [(100, Correction::Repeat(_))]), "{large:?}");
    }

    #[test]
    fn predicted_latency_adds_period_buffer_phase_and_lookahead() {
        // Capture period 10 + buffer 10 + margin 2 + half a period 5 + lookahead 63 / 48.
        let none = predicted_latency(10, None).total_ms();
        assert!((none - (27.0 + 63.0 / 48.0)).abs() < 1e-4, "without timing: {none}");
        let t = DeviceTiming { capture_period_ms: 3.0, capture_stream_ms: 7.0, render_stream_ms: 4.0 };
        let with = predicted_latency(20, Some(&t)).total_ms();
        assert!((with - (3.0 + 20.0 + 2.0 + 1.5 + 63.0 / 48.0 + 4.0)).abs() < 1e-4, "with timing: {with}");
    }

    #[test]
    fn audio_thread_flushes_denormals_to_zero() {
        let tiny = thread::spawn(|| {
            flush_denormals_to_zero();
            std::hint::black_box(f32::MIN_POSITIVE) * std::hint::black_box(0.5)
        });
        assert_eq!(tiny.join().unwrap(), 0.0);
    }
}
