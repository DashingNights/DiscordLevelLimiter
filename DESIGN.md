# LevelLimiting design

## Purpose

Discord mixes every friend's voice into one output stream. The voices in that stream differ in level by 20 dB or more, cheap microphones add hiss, and aggressive noise suppression removes the upper mids that make speech intelligible. LevelLimiting sits between Discord and the listening device. It applies a noise gate, EQ, a compressor, and a limiter to that stream, and it passes the result on with as little added delay as Windows shared-mode audio allows. A friend who screams into the microphone is still heard, but the limiter holds the scream at a ceiling and its release turns it down for a moment instead of muting it.

The app is a single Windows binary with a small window and a system tray icon.

## Signal path

The user sets Discord's output device to a spare VB-Cable input. The app captures the matching cable output and renders to whichever device the user picks.

```
Discord output -> CABLE-D Input -> CABLE-D Output (capture) -> LevelLimiting -> chosen render device
                                                                                (speakers, Voicemeeter AUX Input, VAIO3 Input)
```

No driver is written, because the target machine already has VB-Cable, VB-Cable A to D, and Voicemeeter Potato installed.

On the target machine, Discord currently outputs to CABLE-C Input, and Voicemeeter Potato's hardware input 4 reads CABLE-C Output. The app therefore goes in front of CABLE-C. Discord's output device moves to CABLE-D Input, and the app reads CABLE-D Output and plays into CABLE-C Input. Voicemeeter's configuration is not changed. If the app read CABLE-C Output directly instead, Voicemeeter would still receive the raw audio from the same cable, and the user would hear the raw and the processed audio together.

```
before: Discord -> CABLE-C Input -> CABLE-C Output -> Voicemeeter strip 4
after:  Discord -> CABLE-D Input -> CABLE-D Output -> LevelLimiting -> CABLE-C Input -> CABLE-C Output -> Voicemeeter strip 4
```

The input can also be Discord itself. The input picker's first entry, "Discord (direct)", stores `input_id = "process:Discord.exe"`, and the engine then captures the stream of Discord's voice process through WASAPI process loopback instead of a capture device. Discord plays its sound from two processes. Its renderer (the child of the root Discord.exe whose command line has `--type=renderer`) runs the voice engine and plays the call to Discord's Output Device. An audio helper (`--type=utility --utility-sub-type=audio.mojom.AudioService`) plays the interface sounds, such as pings and mute clicks, to the system default device. A level reading of each session on 2026-12-05 showed the call only on the renderer and a mute click only on the helper. The engine therefore captures the renderer alone, because capturing the whole tree processed the interface sounds as well, and the user heard them twice. That path skips the CABLE-D Output capture and its buffering, which cut about 67 ms against reading CABLE-D. Process loopback still captures Discord's audio when Discord plays to a device that nobody listens to, and Discord must play to such a device, because the user would otherwise hear Discord twice: once raw from Discord's own output device and once processed from the app. Discord's output device therefore stays on a cable that nothing reads in this routing, which is CABLE-B Input in the user's setup since 2026-12-05.

```
direct: Discord (process loopback) -> LevelLimiting -> CABLE-C Input -> CABLE-C Output -> Voicemeeter strip 4
        Discord's own output       -> CABLE-D Input  (not listened to)
```

The routing above is a suggestion, not a rule. Both device lists offer every capture and every render device, and the user may pick any pair. When the input and the output are the two ends of the same VB-Cable, the UI shows a red warning under the device pickers: "Input and output are the same cable, so the output feeds back into the input." The engine still starts. That case is detected by both names starting with "CABLE" and having the same text in brackets ("VB-Audio Cable C"), in a pure function `same_cable(input_name, output_name) -> bool` in `audio.rs` with a test.

## Stack and build

- Rust, 2024 edition, one binary crate named `levellimiting`.
- Crates: `wasapi`, `eframe`, `tray-icon`, `serde` (derive), `serde_json`, and `windows` with only the features needed for `ShowWindow`, `SetForegroundWindow`, and the HKCU Run key. No other crates.
- Exact APIs are read from the crate sources under `~/.cargo/registry/src` after `cargo add`. They are not guessed from memory, because these crates change their APIs between minor versions.
- The project lives on Google Drive. A local `.cargo/config.toml`, which is not committed, sets `[build] target-dir` to a folder outside Drive so that build artifacts are not synced.
- `main.rs` starts with `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` so that the release build opens no console.
- Release profile: `opt-level = 3`, `lto = "thin"`, `strip = true`.

## Files

| File | Owns |
|---|---|
| `src/dsp.rs` | `Params`, EQ presets, the processing chain, and its tests. Pure Rust with no Windows types. |
| `src/audio.rs` | Device listing, the engine thread, the stream loop, and clock-drift handling. |
| `src/sys.rs` | Config file, autostart registry value, window show and hide, tray icon and icon pixels. |
| `src/main.rs` | The eframe app and its UI. |
| `examples/probe.rs` | End-to-end measurement on real devices. |

## Data shapes

All parameter structs are `Clone + Copy + PartialEq + Serialize + Deserialize` with `#[serde(default)]`, so that a config written by an older build still loads.

```rust
pub struct Params {
    pub bypass: bool,
    pub gate: GateParams,
    pub eq: EqParams,
    pub comp: CompParams,
    pub limiter: LimiterParams,
    pub output_gain_db: f32,
}
pub struct GateParams    { pub enabled: bool, pub threshold_db: f32, pub range_db: f32, pub hold_ms: f32, pub release_ms: f32 }
pub struct EqParams      { pub low_cut_hz: f32 /* 0 = off */, pub low_shelf_db: f32, pub low_shelf_hz: f32, pub mid_db: f32, pub mid_hz: f32, pub mid_q: f32, pub high_shelf_db: f32, pub high_shelf_hz: f32 }
pub struct CompParams    { pub enabled: bool, pub threshold_db: f32, pub ratio: f32, pub knee_db: f32, pub attack_ms: f32, pub release_ms: f32, pub makeup_db: f32 }
pub struct LimiterParams { pub enabled: bool, pub ceiling_db: f32, pub release_ms: f32 }

pub enum EqPreset { Natural, LowCut, LowCutMidBoost, MidBoost, Clarity }
impl EqPreset {
    pub const ALL: [EqPreset; 5];
    pub fn name(self) -> &'static str;
    pub fn eq(self) -> EqParams;
}
pub fn matching_preset(eq: &EqParams) -> Option<EqPreset>;
```

The selected preset is derived by comparing the current `EqParams` with each preset. There is no stored "current preset" field, which means that moving any EQ slider shows "Custom" without a second field to keep in sync.

### EQ presets

Every preset sets the low shelf to 250 Hz, the high shelf to 6 kHz, and the mid Q to 1.0. The shelves use slope 1. The user can change every one of these values afterwards, and the preset label then shows "Custom".

| Preset | Low cut | Low shelf | Mid | High shelf |
|---|---|---|---|---|
| Natural | off | 0 dB | 0 dB at 2.5 kHz | 0 dB |
| Low cut | 100 Hz | 0 dB | 0 dB at 2.5 kHz | 0 dB |
| Low cut + mid boost | 120 Hz | -2 dB | +4 dB at 2.5 kHz | 0 dB |
| Mid boost | off | 0 dB | +4 dB at 2.5 kHz | 0 dB |
| Clarity (crushed mics) | 150 Hz | -3 dB | +5 dB at 3 kHz | +4 dB |

The Clarity preset targets microphones run through heavy noise suppression, which removes presence and air. It cuts mud and lifts the 3 kHz region where consonants sit.

### Defaults

| Stage | Default |
|---|---|
| Gate | on, threshold -50 dB, range -25 dB, hold 150 ms, release 150 ms |
| EQ | Low cut preset |
| Compressor | on, threshold -30 dB, ratio 3, knee 6 dB, attack 5 ms, release 120 ms, makeup +10 dB |
| Limiter | on, ceiling -10 dBFS, release 250 ms |
| Output gain | 0 dB |
| Bypass | off |

The gate range is -25 dB and not a full cut, because a full cut makes word endings and breaths drop out audibly.

## Processing chain

```rust
pub struct Chain { /* sample rate, last Params, biquads per channel, gate, compressor, limiter state */ }
impl Chain {
    pub fn new(sample_rate: f32) -> Self;
    pub fn set_params(&mut self, p: &Params); // recomputes coefficients only when p differs from the stored copy
    pub fn process(&mut self, buf: &mut [[f32; 2]]) -> Meters;
}
pub struct Meters { pub in_peak: f32, pub out_peak: f32, pub gate_open: bool, pub gain_reduction_db: f32 }
```

The order is low cut, gate, EQ (low shelf, mid, high shelf), compressor with makeup, output gain, and limiter. The gate follows the low cut so that rumble does not hold it open. `gain_reduction_db` is the compressor plus the limiter reduction, as a positive number, taken as the maximum over the block.

The limiter's delay line of `LIMITER_LOOKAHEAD_FRAMES - 1` frames stays in the signal path in every state, including bypass and a disabled limiter. Toggling either therefore never shifts the audio in time and never replays stale frames from the delay line. With bypass on, the buffer passes through that delay line only, and the meters still report it.

Parameter changes must not click:

- Output gain and compressor makeup ramp linearly from the old to the new value across one block.
- All four EQ biquads run at all times. A band at 0 dB, or a low cut that is off, gets unity coefficients instead of being skipped, so a band that switches on continues from a warm state instead of starting from zero. The checker measured a deviation 5.5 dB below a test tone when switching from Natural to Clarity under the old skip rule.
- The audio thread sets the x86 flush-to-zero and denormals-are-zero flags (MXCSR) once at thread start. During long silence the IIR and envelope states decay into denormal floats, which the checker measured at 75.8 µs per block against 50.1 µs with the flags set.

Every stage is stereo-linked: one detector per stage reads `max(|L|, |R|)`. A time constant `t` in milliseconds becomes the one-pole coefficient `exp(-1 / (t * 0.001 * sample_rate))`.

- **Biquads.** RBJ Audio EQ Cookbook formulas in transposed direct form II, `f32` state per channel. The high-pass uses Q 0.707. A band at 0 dB, or a low cut of 0 Hz, uses unity coefficients.
- **Gate.** The detector envelope jumps to a new peak at once and decays with a 10 ms time constant. The gate opens when the envelope reaches the threshold. It closes when the envelope has stayed below the threshold minus 6 dB of hysteresis for longer than `hold_ms`. The gain moves toward 1 with a 1 ms time constant while open and toward `10^(range_db / 20)` with `release_ms` while closed.
- **Compressor.** Feed-forward, peak detector in dB, soft knee of `knee_db` (0 gives a hard knee). The static gain reduction is `(1 - 1/ratio) * over`, where `over` is the level above the threshold after the knee. The reduction rises with `attack_ms` and falls with `release_ms`. Makeup gain is applied after it.
- **Limiter.** Lookahead of L = 64 frames. For each frame the required gain is `min(1, ceiling / max(|L|, |R|))`. That sequence goes through a running minimum over the last L values, then a release stage that drops at once and rises toward the minimum with `release_ms`, then a moving average over L values. The result multiplies the signal delayed by L - 1 frames. Each averaged gain is at most the required gain of the frame it is applied to, so the output stays at or under the ceiling without clipping. A final clamp to the ceiling covers float rounding.

## Shared state between threads

```rust
pub struct Shared {
    pub params: Mutex<Params>,         // UI writes on change; audio thread try_lock()s once per block
    pub status: Mutex<EngineStatus>,   // audio thread writes on transitions only
    pub meters: MeterAtomics,          // AtomicU32 holding f32 bits, written once per block
}
pub enum EngineStatus { Idle, Starting, Running { sample_rate: u32, timing: DeviceTiming }, Retrying { reason: String } }
pub struct DeviceTiming { pub capture_period_ms: f32, pub capture_stream_ms: f32, pub render_stream_ms: f32 }
```

The audio thread never waits on the params lock. When `try_lock` fails it keeps the copy from the previous block. `Idle` means that no input or output device is chosen.

## Audio engine

```rust
pub struct DeviceInfo { pub id: String, pub name: String }
pub fn list_devices() -> (Vec<DeviceInfo>, Vec<DeviceInfo>); // (capture, render)
pub fn default_render_id() -> Option<String>;
pub struct Engine { /* stop flag, join handle */ }
impl Engine { pub fn start(input_id: String, output_id: String, buffer_ms: u32, shared: Arc<Shared>) -> Engine; }
impl Drop for Engine { /* set stop, join */ }
```

`list_devices` and `default_render_id` run on a short-lived thread that initialises COM as MTA. The eframe UI thread is already STA because winit initialises OLE, and an MTA call on it would fail.

The engine thread runs a supervisor loop. It sets `Starting` and calls `run_stream`. When `run_stream` returns an error, the thread sets `Retrying` with the message, waits one second in 50 ms steps while checking the stop flag, and tries again. This retry covers Voicemeeter restarting its audio engine and devices being unplugged, both of which invalidate WASAPI streams.

`run_stream` does the following:

1. Initialise COM as MTA and find both devices by ID.
2. Open the capture stream in shared, event-driven mode, and the render stream in shared, polling mode with a 100 ms buffer. Both request 48 kHz, 2 channels, 32-bit float, with autoconvert on. Autoconvert makes Windows resample each device's mix format, so both sides run at 48 kHz whatever the devices are set to.
3. Start both streams and wait on the capture event in a loop until the stop flag is set. For a device input, two seconds without any capture data is an error. A process source keeps delivering silent packets while the process plays nothing, and even after it exits, so it has no timeout; the engine instead checks a handle to the process on every wake and returns an error when the process has exited, which makes the retry find the new voice process.
4. On each wake, read every available packet into a preallocated buffer, writing zeros for packets flagged silent. Copy the params if `try_lock` succeeds, process the block, store the meters, and append the block to a preallocated `VecDeque<[f32; 2]>` of pending frames.
5. Pass the render padding at this wake, the measured latency, the pending length, and whether the processed block is quiet (peak under -50 dBFS) to `DriftControl::on_wake`, apply the returned `Correction`, and then write as many pending frames as the render buffer has room for.
6. Measure the app's own latency for this block (see "Latency readout") and store its 1 s moving average in the meters.
7. Set `Running { sample_rate: 48000, timing }` after the first block is written. `timing` holds the capture device period from `GetDevicePeriod`, or 10 ms when the client reports none (a process-loopback client returns "Not implemented"), and both streams' `GetStreamLatency` values, in milliseconds.

### Drift correction

The capture source and the output device run on separate clocks, so one of them slowly gains on the other. The app holds its own latency steady against that drift. The quantity held is the latency measured from the device clocks (see "Latency readout"), not the render padding. The render engine takes one 10 ms period at a time, while a cable may deliver 20 or 30 ms per wake. As a result, the padding seen at a wake jumps by a period or a block whenever a pull moves across the wake, whereas the measured latency does not.

```rust
pub struct DriftControl { /* target, needs of the last 50 wakes, offset, expected latency, avg */ }
pub enum Correction { None, Repeat(usize), Drop(usize) }
impl DriftControl {
    pub fn new(target_frames: u32) -> Self;
    // pure; quiet means the processed block's peak is under -50 dBFS
    pub fn on_wake(&mut self, padding: u32, latency: Option<f32>, pending: usize, capacity: u32, quiet: bool) -> Correction;
}
```

A wake's need is `latency - padding`. It is the age of the block's first frame plus the output device's own lag behind the render engine, and the app cannot change it. The control holds the latency at `offset + hold`, where `hold` is the target plus two margins of 48 frames: 1 ms for wake jitter and 1 ms for the deadband. The offset is the need of the wake with the lowest padding, which means that holding this reference keeps the lowest padding at `hold`.

The phase between render pulls and capture wakes moves every need by up to one period. This happens slowly with clock drift, and back and forth while a pull sits next to a wake. The offset is therefore learnt and then held rather than tracked. A tracked offset would step the latency by a period each time. A held offset lets the padding at the neediest wake move by up to one period, which the target of at least one period covers.

- **Learning.** Over 50 wakes the offset follows the third-largest need in the window. Ignoring the two largest stops a late wake or a few old packets from setting the offset. On the test machine the process loopback delivered three packets about 37 ms old when it started, and CABLE-D delivered packets up to 89 ms old in its first seconds.
- **Holding.** After learning, the offset stays put until the window's third-largest need moves past it by more than one period, upward, or by more than one period and one margin, downward, as when old start-up packets leave the window. A wake that finds the padding under one margin raises the offset to its own need at once, because the output ran dry there.
- **Jumps.** A latency that differs by more than 360 frames (three quarters of a period) from the one the previous wake left is an event, and a drop starts a new learning window. The process loopback skips a packet when its source starts or stops a stream, which drops the latency by 10 ms or more and moves the need by 5 to 16 ms in either direction. The threshold sits above the wake-to-wake noise of the clock reading, which reached 5.2 ms on CABLE-D.
- **Underrun guard.** A latency more than half a period below the reference means that the output ran dry or the start fill fell short, and the control returns `Repeat(reference - latency)` at once. Without a latency reading, a padding under 48 frames returns `Repeat(hold - padding)`.
- **Overflow guard.** If `padding + pending` exceeds `capacity`, the control returns `Drop` of the excess.
- **Average.** A 1 s moving average of the latency decides the remaining corrections. Each correction shifts the average by its own size, and a jump or a guard repeat restarts the average at this wake's latency.
- **Quiet blocks.** On a block whose processed peak is under -50 dBFS, an average more than 2 ms away from the reference is corrected in one step. The step is a `Repeat` of the shortfall or a `Drop` of the excess, up to the pending frames. While the control is learning, only an error of more than one period is corrected this way, because the offset may still rise by up to a period. Voice chat pauses between sentences, which means that a large correction waits for a pause.
- **Steady state.** Otherwise, once learnt, an average above `reference + 48` frames returns `Drop(1)`, below `reference - 48` returns `Repeat(1)`, and in between `None`.

`Repeat(n)` inserts `n` copies of the last output frame (zeros before any output) ahead of the new block. `Drop(n)` removes the oldest `n` pending frames. One frame per wake removes up to 100 frames a second, which is about 40 times the drift between two clocks 50 ppm apart, so the steady state keeps up. The single-frame rule carries a `ponytail:` comment, because adaptive resampling is the upgrade if even single-frame steps are heard.

The minimum `buffer_ms` is 10 ms (range 10..=40), because in shared mode the render engine takes one 10 ms period from the buffer at a time. A capture wake that arrives late, just after an engine pull, must still find a full period waiting, or the engine plays silence.

The loop does not allocate after warm-up, does not block on a lock, and does not print.

## Latency readout

The app shows how many milliseconds it adds. While the engine runs, the figure is measured from the device clocks. While it does not run, the figure is a prediction from the settings.

A sample waits for the rest of its capture block, which is one capture period for the first sample of the block. It is then written behind a render padding held at `buffer_ms` by the drift correction. The render engine takes 10 ms periods from that buffer, and the wait for the next engine pull adds between 0 and one period depending on the phase between the two devices, which is half a period on average. The limiter's delay line adds 1.31 ms in every state.

### Measurement while running

For each block, the engine computes the latency of the block's first sample:

```
app_ms = (qpc_now - qpc_first_capture_sample) + time until the render device plays that sample
```

The first term uses the QPC position returned with the capture packet. The second term comes from the render stream's `IAudioClock`: `(frames_written_before_block - device_position) / 48 - (qpc_now - qpc_of_device_position)`, in ms. If the `wasapi` crate does not expose `IAudioClock`, the second term falls back to `padding_before_write / 48 + render_stream_ms`, and the tooltip says that the fallback is in use. The limiter delay of 1.31 ms is added. The engine stores a 1 s moving average of `app_ms` in the meters.

### Prediction while stopped

```rust
pub struct LatencyBreakdown { pub capture_period_ms: f32, pub buffer_ms: f32, pub engine_phase_ms: f32, pub limiter_ms: f32, pub device_ms: f32 }
impl LatencyBreakdown { pub fn total_ms(&self) -> f32 }
pub fn predicted_latency(buffer_ms: u32, timing: Option<&DeviceTiming>) -> LatencyBreakdown; // pure, in audio.rs
```

- `capture_period_ms` comes from `timing`, or 10 ms without it.
- `engine_phase_ms` is half the capture period, the average of a wait that ranges from 0 to one period.
- `limiter_ms` is `(LIMITER_LOOKAHEAD_FRAMES - 1) / 48`, 1.31 ms, in every state, as the delay line is always in the path. `LIMITER_LOOKAHEAD_FRAMES = 64` is a public constant in `dsp.rs`, so the readout and the limiter cannot disagree.
- `device_ms` is `render_stream_ms` from `timing`, or 0 without it.

### Display

The header shows "Adds 24 ms" while running, from the measurement, and "Adds at least 26 ms (estimate)" before a measurement exists, from the prediction. The prediction cannot see the buffering inside a virtual cable, which made it read 28 ms against a measured 74 ms on CABLE-D, and the words "at least" state that it is a lower bound. Its tooltip opens with "Virtual cables add buffering that can only be measured while audio runs." Moving the buffer slider changes the prediction at once and the measurement after the engine restarts. The hover tooltip lists the parts of the prediction next to the measured total. It also states that the delay inside VB-Cable and Voicemeeter is not included, because Windows does not report it, and that one extra cable adds its own delay on top.

### Check against the probe

The probe's added latency covers the app plus one extra cable. Its `--cable` mode measures one cable alone. The app's measured figure must be within 3 ms of the probe's added latency minus the cable figure, averaged over three runs. A larger gap means that the measurement is wrong, and it is corrected before release.

## Config and system integration

```rust
#[serde(default)]
pub struct AppConfig {
    pub input_id: Option<String>,    // a capture device id, or "process:Discord.exe"
    pub output_id: Option<String>,   // first run: default render device
    pub buffer_ms: u32,              // default 10, range 10..=40
    pub params: Params,
    pub start_minimized: bool,       // default false
    pub close_to_tray: bool,         // default true
}
```

- `input_id` holds either a WASAPI capture device id or `process:<exe>`. The UI only offers `process:Discord.exe`. The engine looks up the voice process (the root's `--type=renderer` child) on each start, so the stored value stays valid when Discord restarts with a new PID.
- The config is stored at `%APPDATA%\LevelLimiting\config.json`. A missing or unparseable file gives the defaults, as the file is a boundary and a bad file must not stop the app. A save writes `config.json.tmp` and renames it over the old file, so that a crash cannot leave a truncated file.
- Loaded values are clamped to the UI ranges by `AppConfig::sanitized()`, which also replaces any NaN or infinity with the default for that field. The checker showed that a hand-edited `mid_q` of 0 produced NaN output that stayed in the filter state after the value was corrected, which silenced the output until the engine restarted.
- The UI saves when the config differs from the last saved copy and no pointer button is held. Dragging a slider therefore writes once on release, and the file is always current when the app quits. The last saved copy is updated only when the save succeeds, so a failed save is retried on the next frame.
- Start with Windows is not stored in the config. Its single source of truth is the registry value `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\LevelLimiting`, set to the quoted path of `std::env::current_exe()`. `sys.rs` exposes `autostart_enabled() -> bool` and `set_autostart(bool) -> Result<(), String>`.
- `show_window(hwnd)` calls `ShowWindow` with `SW_SHOW` (and `SW_RESTORE` when minimised) and then `SetForegroundWindow`. `hide_window(hwnd)` calls `ShowWindow` with `SW_HIDE`. Win32 is used here instead of egui viewport commands, because eframe does not run `update()` while the window is hidden, and a command queued from the tray would never be processed. The HWND is found by enumerating the UI thread's windows for the title "LevelLimiting". If no HWND was found, a close request exits the app instead of being cancelled, as a cancelled close with nothing to hide would leave a window that cannot be closed.
- The tray icon and the window icon use the same 32x32 RGBA image, generated in code (for example a rounded square with three level bars). The tray menu has "Show LevelLimiting" and "Quit", and a left click on the icon shows the window. The handlers are installed with `TrayIconEvent::set_event_handler` and `MenuEvent::set_event_handler`, which run inside winit's message pump on the main thread even while the window is hidden. "Quit" calls `std::process::exit(0)`, which is safe because the config is already saved.
- The tray icon is created inside the eframe app creator closure, on the main thread after the event loop exists, and it is kept alive in the app struct.
- When `start_minimized` is set and the tray icon exists, the first frame sends `ViewportCommand::Visible(false)`. eframe 0.38 ignores `with_visible(false)`, because it shows the window after the first frame, and it runs viewport commands after that show. The window is therefore visible for about 10 ms at start.

## UI

The window is landscape, in egui's dark theme: 1040 by 620 pixels by default, resizable, with a minimum of 900 by 560. Nothing is a tall single column. The layout has three rows, and a meter column runs down the right edge beside the lower two rows.

```
top bar      Bypass | status | "Adds at least 21 ms (estimate)" | Discord audio from [combo] -> Play to [combo] [Refresh] | [Settings]
             (hint or same-cable warning line, only when one applies)
EQ row       preset buttons + Custom label + Reset
             response curve, 20 Hz to 20 kHz, with draggable band handles          | meters
             band strip: Low cut | Low shelf | Mid | High shelf                     | In, GR, Out
dynamics row Gate | Compressor | Limiter | Output   (four framed columns)         | gate dot
```

### Top bar

The top bar holds the Bypass toggle, the status from `EngineStatus`, the latency readout with its tooltip, the two device combo boxes with a refresh button, and a "Settings" menu button. The menu holds Start with Windows, Start minimised to tray, Close button sends to tray, and Output buffer (ms). The buffer slider in the menu changes the latency readout at once. While no input is chosen, a hint line under the top bar reads: "Set Discord's Output Device to a spare cable such as CABLE-D Input, then pick CABLE-D Output here." The same-cable warning uses the same line, in red.

The input combo lists "Discord (direct)" first, ahead of the capture devices. `main.rs` adds it as one more `DeviceInfo` to the input list, so the combo shows its name while it is selected, and the same-cable check never matches it, as its name does not start with "CABLE". Its hover text reads: "Reads Discord's audio directly, with less delay than a cable. Set Discord's output device to one you do not listen to, such as CABLE-D Input. Otherwise you hear Discord twice."

While the input is a `process:` source, a `Retrying` status whose reason is that the process is not running or has exited shows "Waiting for Discord" in the normal text colour, with the engine's reason as hover text, because Discord not running is an expected state and not a fault. Any other reason, such as a missing output device, and any device input keep "Retrying: <reason>" in orange.

Discord (direct) still needs Discord's own output to go to a device that nobody listens to, because process loopback copies the voice but does not silence it. The app relies on VB-Audio's base VB-CABLE for that device rather than shipping its own driver, which would need a Microsoft-signed kernel driver and an EV certificate. `audio::has_vb_cable` looks for a playback device whose name ends in "(VB-Audio Virtual Cable)", which the A+B and C+D packs do not use. While the input is Discord (direct) and that device is missing, a line under the device row explains the need and offers "Get VB-CABLE", which opens https://vb-audio.com/Cable/. The release does not bundle VB-CABLE. The package's own readme says that integrating it into another installation procedure needs the author's agreement, while the licensing page allows bundling, so bundling waits for VB-Audio's written agreement. `scripts/package.ps1` builds an app-only zip.

The app is built with eframe's `accesskit` feature, which exposes the egui widgets to Windows UI Automation, so a screen reader can read the controls by name.

### EQ editor

The EQ editor fills the width of the window, as the frequency axis runs from left to right.

- **Response curve.** The x axis is logarithmic from 20 Hz to 20 kHz, with grid lines at 50, 100, 200, 500, 1k, 2k, 5k, and 10k Hz. The y axis runs from -18 to +18 dB, with a grid line every 6 dB and a stronger line at 0 dB. The curve is the combined magnitude response of the EQ bands, sampled at 256 log-spaced frequencies and recomputed only when `EqParams` changes. It comes from a pure function `eq_response_db(eq: &EqParams, sample_rate: f32, freq_hz: f32) -> f32` in `dsp.rs`, which uses the same coefficient functions as the chain, so the curve cannot disagree with what is heard.
- **Handles.** Each band has one round handle on the graph, in its own colour, labelled LC, L, M, and H. Dragging L, M, or H moves frequency on x and gain on y. The mouse wheel over M changes its Q. LC moves on x only and sits on the curve. When the low cut is off (0 Hz), its handle is grey at the left edge, and dragging it to the right turns the low cut on. A double click on LC switches it between off and 100 Hz. Hovering a handle shows its values in a tooltip. Ranges: low cut 20 to 500 Hz, low shelf 50 to 1000 Hz, mid 200 to 8000 Hz, high shelf 1 to 16 kHz, gains -15 to +15 dB, Q 0.3 to 5.
- **Band strip.** Under the graph, four columns sit side by side, one per band, with a `DragValue` for each of that band's fields. They allow exact typed values, and they stay in step with the handles because both edit the same `EqParams`.
- **Presets.** A row above the graph has one selectable button per preset, highlighted from `matching_preset`, a "Custom" label when none matches, and the EQ Reset.

### Dynamics row

Gate, Compressor, Limiter, and Output are four framed columns of equal width side by side. Each column has a header with its name, an enable checkbox (except Output), and a Reset, followed by a compact slider for every field of its params struct.

### Meters

The meter column on the right has three vertical bars: In and Out in dBFS from -60 to 0 with a peak-hold decay drawn in the UI, and gain reduction from 0 to 24 dB growing downwards. A dot under them shows the gate open or closed.

Every field of `Params` has a control, and every section has a Reset that restores its defaults. Nothing the user can choose is refused. Choices that are likely mistakes, such as the same cable at both ends, produce a warning only.

A close request with `close_to_tray` set sends `CancelClose` and hides the window. Without it the app exits normally. The UI repaints every 33 ms while visible, for the meters. A change of input, output, or `buffer_ms` drops the old `Engine`, which joins its thread, and starts a new one.

## Probe

`examples/probe.rs` proves the path on real devices while the app runs. Its arguments are `--play <name>`, `--raw <name>`, and `--processed <name>`, each matched as a substring of a device name. It renders a test signal at 48 kHz into the play device and records the raw cable capture and the app's processed output at the same time. The signal is:

```
1.0 s silence | 0.3 s 1 kHz sine at -1 dBFS | 0.7 s silence | 1.0 s 1 kHz sine at -40 dBFS | 0.5 s silence | 1.0 s white noise at -70 dBFS | 1.0 s silence
```

It prints:

- added latency, as the onset of the loud burst (first sample above -30 dBFS) in the processed capture minus its onset in the raw capture, in ms;
- the loud burst's peak in raw and processed, in dBFS;
- the -40 dBFS tone's RMS in raw and processed, which shows the compressor makeup lifting a quiet voice;
- the noise RMS in raw and processed, which shows the gate's attenuation.

Both captures need a common time base. The probe uses the QPC position returned with each capture packet if the `wasapi` crate exposes it, and otherwise stamps each packet with `Instant::now()` at read time. It prints which method it used. It exits non-zero when the burst is not found in either capture.

The `--cable <name>` mode measures one cable alone, without the app. It renders the same signal into the render device whose name contains `<name> Input` and records the capture device whose name contains `<name> Output`. The burst onset is timed on the render side through the render stream's `IAudioClock` (device position and its QPC, interpolated to the onset frame) and on the capture side through the packet QPC. It prints the cable latency in ms. The difference between the probe's added latency and this figure is the app's share, which DESIGN.md "Latency readout" compares with the app's own measurement.

## Tests

One `#[cfg(test)]` module in `dsp.rs` asserts behaviour at 48 kHz:

- Limiter: a 0 dBFS 1 kHz sine with the ceiling at -10 dBFS never exceeds the ceiling plus 1e-6, and its output peak is within 1 dB of the ceiling, so it is limited and not muted.
- Gate: -70 dBFS white noise with only the gate enabled (threshold -50, range -25) comes out 25 dB quieter, within 2 dB, after settling.
- Compressor: with only the compressor enabled, a -40 dBFS sine gains the makeup within 1 dB, and a -6 dBFS sine gains at least 10 dB less than the makeup.
- Low cut: at 120 Hz, a 40 Hz sine loses at least 12 dB and a 1 kHz sine loses less than 1 dB.
- Presets: `matching_preset(&p.eq())` returns `Some(p)` for every preset, and returns `None` after `mid_db` is changed.
- Response curve: `eq_response_db` gives 0 dB within 0.01 dB everywhere for Natural, +4 dB within 0.1 dB at 2.5 kHz for Mid boost, and at most -12 dB at 40 Hz for a 120 Hz low cut.
- Bypass: the output equals the input delayed by `LIMITER_LOOKAHEAD_FRAMES - 1` frames exactly, and toggling bypass or the limiter mid-stream causes no jump in time alignment.
- Smoothing: on a 1 kHz sine, a jump of output gain from +12 dB to 0 dB, and a switch from Natural to Clarity, give no sample-to-sample step larger than 1.5 times the largest steady-state step of the new setting.
- Sanitising: a config whose `mid_q` is 0 and whose `threshold_db` is NaN loads as finite, in-range values, and one second of processed audio contains no NaN.

One `#[cfg(test)]` module in `audio.rs` drives `DriftControl` with a modelled render engine that takes 480 frames every 10 ms, for one simulated hour at -50, 0, and +50 ppm, with 1 ms of random wake jitter and target 480:

- After the first 2 s, the padding at wake stays within the target plus or minus 96 frames (2 ms).
- No correction except the underrun guard moves more than one frame.
- At 0 ppm the underrun guard never fires.
- The hour also runs with every block quiet, which would show any step of the reference.
- Old packets at the start settle at the floor within 60 wakes.
- Large corrections wait for a quiet block.
- A wake that finds the output dry refills it at once.
- A guard repeat is not taken back on the next quiet block.

This module also keeps the tests of `same_cable` and `predicted_latency`, the latter updated for the new `LatencyBreakdown`.

## Not in version 1

- A single-instance guard.
- Processing per friend. Discord mixes all voices before its output, so the app only sees the mix.
- Adaptive resampling for clock drift.
- macOS and Linux.
