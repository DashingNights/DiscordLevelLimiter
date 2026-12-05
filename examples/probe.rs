//! End-to-end measurement while the app runs:
//! `cargo run --release --example probe -- --play "CABLE-D Input" --raw "CABLE-D Output" --processed "VAIO3"`
//! One cable alone, without the app: `cargo run --release --example probe -- --cable "CABLE-A"`
//! `--lead <s>` sets the silence before the burst. `--restart <s>` first plays that much silence on
//! a render stream that is then stopped, and plays the signal on a new stream 1 s later.
use std::error::Error;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use wasapi::{Device, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat, initialize_mta};

const RATE: usize = 48_000;
type Res<T> = Result<T, Box<dyn Error + Send + Sync>>;

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-10).log10()
}

fn find(dir: Direction, part: &str) -> Res<Device> {
    let coll = DeviceEnumerator::new()?.get_device_collection(dir)?;
    for d in &coll {
        let d = d?;
        if d.get_friendlyname()?.to_lowercase().contains(&part.to_lowercase()) {
            return Ok(d);
        }
    }
    Err(format!("no {dir:?} device matches {part:?}").into())
}

fn fmt() -> WaveFormat {
    WaveFormat::new(32, 32, SampleType::Float, RATE, 2, None)
}

fn signal(lead_secs: f32) -> Vec<f32> {
    let mut s = Vec::new();
    let mut seed: u32 = 0x9e37_79b9;
    let mut push = |secs: f32, f: &mut dyn FnMut(usize) -> f32| {
        for n in 0..(secs * RATE as f32) as usize {
            s.push(f(n));
        }
    };
    let sine = |a: f32| move |n: usize| a * (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / RATE as f32).sin();
    push(lead_secs, &mut |_| 0.0);
    push(0.3, &mut sine(10f32.powf(-1.0 / 20.0)));
    push(0.7, &mut |_| 0.0);
    push(1.0, &mut sine(10f32.powf(-40.0 / 20.0)));
    push(0.5, &mut |_| 0.0);
    let a = 10f32.powf(-70.0 / 20.0);
    push(1.0, &mut |_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        a * ((seed as f32 / u32::MAX as f32) * 2.0 - 1.0)
    });
    push(1.0, &mut |_| 0.0);
    s
}

/// Mono samples (left channel) and, per packet, (first sample index, QPC position in 100 ns).
struct Recording {
    samples: Vec<f32>,
    stamps: Vec<(usize, u64)>,
}

impl Recording {
    fn time_hns(&self, i: usize) -> f64 {
        let k = self.stamps.partition_point(|&(start, _)| start <= i).saturating_sub(1);
        let (start, ts) = self.stamps[k];
        ts as f64 + (i - start) as f64 * 1e7 / RATE as f64
    }

    fn onset(&self) -> Option<usize> {
        onset(&self.samples)
    }

    fn window(&self, from: usize, secs_after: f32, secs_len: f32) -> &[f32] {
        let a = (from + (secs_after * RATE as f32) as usize).min(self.samples.len());
        let b = (a + (secs_len * RATE as f32) as usize).min(self.samples.len());
        &self.samples[a..b]
    }
}

/// First sample above -30 dBFS.
fn onset(x: &[f32]) -> Option<usize> {
    let thr = 10f32.powf(-30.0 / 20.0);
    x.iter().position(|v| v.abs() > thr)
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0, |m, v| m.max(v.abs()))
}

fn record(name: String, stop: Arc<AtomicBool>) -> Res<Recording> {
    let _ = initialize_mta();
    // "self" records this process's own output through process loopback, with no device in between.
    let mut client = if name == "self" {
        wasapi::AudioClient::new_application_loopback_client(std::process::id(), true)?
    } else {
        find(Direction::Capture, &name)?.get_iaudioclient()?
    };
    client.initialize_client(
        &fmt(),
        Direction::Capture,
        StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 500_000 },
        None,
    )?;
    let event = client.set_get_eventhandle()?;
    let cap = client.get_audiocaptureclient()?;
    let mut raw = vec![0u8; 4800 * 8];
    let mut rec = Recording { samples: Vec::new(), stamps: Vec::new() };
    client.start_stream()?;
    while !stop.load(Ordering::Relaxed) {
        if event.wait_for_event(200).is_err() {
            continue;
        }
        while let Some(n) = cap.get_next_packet_size()?.filter(|&n| n > 0) {
            let bytes = n as usize * 8;
            if raw.len() < bytes {
                raw.resize(bytes, 0);
            }
            let (frames, info) = cap.read_from_device(&mut raw[..bytes])?;
            rec.stamps.push((rec.samples.len(), info.timestamp));
            for c in raw[..frames as usize * 8].as_chunks::<8>().0 {
                rec.samples.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            }
        }
    }
    client.stop_stream()?;
    Ok(rec)
}

/// Plays `sig` and returns the render clock's readings: (stream frame playing, its QPC in 100 ns).
fn play(name: &str, sig: &[f32]) -> Res<Vec<(f64, u64)>> {
    let mut client = find(Direction::Render, name)?.get_iaudioclient()?;
    client.initialize_client(
        &fmt(),
        Direction::Render,
        StreamMode::PollingShared { autoconvert: true, buffer_duration_hns: 1_000_000 },
        None,
    )?;
    let render = client.get_audiorenderclient()?;
    let clock = client.get_audioclock()?;
    let freq = clock.get_frequency()? as f64;
    let mut readings = Vec::new();
    let mut read_clock = || -> Res<()> {
        let (pos, qpc) = clock.get_position()?;
        readings.push((pos as f64 * RATE as f64 / freq, qpc));
        Ok(())
    };
    let mut pos = 0;
    let mut out = Vec::new();
    while pos < sig.len() {
        let n = (client.get_available_space_in_frames()? as usize).min(sig.len() - pos);
        out.clear();
        for &v in &sig[pos..pos + n] {
            out.extend_from_slice(&v.to_le_bytes());
            out.extend_from_slice(&v.to_le_bytes());
        }
        render.write_to_device(&out, None)?;
        if pos == 0 {
            // Started with data queued, so stream frame 0 is the signal's first sample.
            client.start_stream()?;
        }
        pos += n;
        read_clock()?;
        thread::sleep(Duration::from_millis(5));
    }
    while client.get_current_padding()? > 0 {
        read_clock()?;
        thread::sleep(Duration::from_millis(5));
    }
    client.stop_stream()?;
    Ok(readings)
}

/// QPC time in 100 ns at which the render device played sample `burst`, from the clock reading nearest to it.
fn rendered_hns(readings: &[(f64, u64)], burst: usize) -> Option<f64> {
    let &(frame, qpc) =
        readings.iter().min_by(|a, b| (a.0 - burst as f64).abs().total_cmp(&(b.0 - burst as f64).abs()))?;
    Some(qpc as f64 + (burst as f64 - frame) * 1e7 / RATE as f64)
}

/// Times the loud burst through one cable: rendered into "<name> Input" and timed there by the
/// render clock, captured from "<name> Output" and timed there by the packet QPC.
fn cable(name: &str) -> ExitCode {
    let sig = signal(1.0);
    let burst = onset(&sig).expect("the test signal has a burst");
    let stop = Arc::new(AtomicBool::new(false));
    let rec_t = {
        let (stop, name) = (stop.clone(), format!("{name} Output"));
        thread::spawn(move || record(name, stop))
    };
    thread::sleep(Duration::from_millis(500));
    let played = play(&format!("{name} Input"), &sig);
    thread::sleep(Duration::from_secs(1));
    stop.store(true, Ordering::Relaxed);
    let (readings, rec) = match (played, rec_t.join().expect("capture thread")) {
        (Ok(p), Ok(r)) => (p, r),
        (p, r) => {
            for e in [p.err(), r.err()].into_iter().flatten() {
                eprintln!("error: {e}");
            }
            return ExitCode::FAILURE;
        }
    };
    let Some(captured) = rec.onset() else {
        eprintln!("loud burst not found in the capture");
        return ExitCode::FAILURE;
    };
    let Some(rendered_hns) = rendered_hns(&readings, burst) else {
        eprintln!("no render clock readings");
        return ExitCode::FAILURE;
    };
    println!("time base: render IAudioClock position and QPC, capture packet QPC");
    println!("cable latency: {:.1} ms", (rec.time_hns(captured) - rendered_hns) / 10_000.0);
    ExitCode::SUCCESS
}

fn arg(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let _ = initialize_mta();
    if let Some(name) = arg(&args, "--cable") {
        return cable(&name);
    }
    let (Some(play_dev), Some(raw_dev), Some(proc_dev)) =
        (arg(&args, "--play"), arg(&args, "--raw"), arg(&args, "--processed"))
    else {
        eprintln!(
            "usage: probe --play <name> --raw <name> --processed <name> [--lead <s>] [--restart <s>]\n       \
             probe --cable <name>"
        );
        return ExitCode::from(2);
    };
    let stop = Arc::new(AtomicBool::new(false));
    let spawn = |name: String| {
        let stop = stop.clone();
        thread::spawn(move || record(name, stop))
    };
    let lead: f32 = arg(&args, "--lead").and_then(|v| v.parse().ok()).unwrap_or(1.0);
    let restart: Option<f32> = arg(&args, "--restart").and_then(|v| v.parse().ok());
    let raw_t = spawn(raw_dev);
    let proc_t = spawn(proc_dev);
    let self_t = spawn("self".to_owned());
    // Long enough for an app capturing this process to find it on its 1 s retry.
    thread::sleep(Duration::from_secs(2));
    if let Some(secs) = restart {
        // Silence on one render stream, a 1 s stop, then the signal on a new stream: Discord's
        // output stops and starts like this when a call is left and joined.
        let unix_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        println!("first stream start unix_ms={unix_ms} secs={secs}");
        if let Err(e) = play(&play_dev, &vec![0.0; (secs * RATE as f32) as usize]) {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
        thread::sleep(Duration::from_secs(1));
    }
    let sig = signal(lead);
    let unix_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    println!("play start unix_ms={unix_ms} lead_s={lead}");
    let burst = onset(&sig).expect("the test signal has a burst");
    let played = play(&play_dev, &sig);
    thread::sleep(Duration::from_secs(1));
    stop.store(true, Ordering::Relaxed);
    let raw = raw_t.join().expect("raw capture thread");
    let processed = proc_t.join().expect("processed capture thread");
    let own = self_t.join().expect("self loopback thread");
    let (readings, raw, processed) = match (played, raw, processed) {
        (Ok(c), Ok(r), Ok(p)) => (c, r, p),
        (p, r, q) => {
            for e in [p.err(), r.err(), q.err()].into_iter().flatten() {
                eprintln!("error: {e}");
            }
            return ExitCode::FAILURE;
        }
    };

    println!("time base: QPC position returned with each capture packet");
    let (Some(ro), Some(po)) = (raw.onset(), processed.onset()) else {
        eprintln!(
            "loud burst not found (raw: {}, processed: {})",
            raw.onset().is_some(),
            processed.onset().is_some()
        );
        return ExitCode::FAILURE;
    };
    let latency_ms = (processed.time_hns(po) - raw.time_hns(ro)) / 10_000.0;
    println!("added latency: {latency_ms:.1} ms");
    if let Some(r) = rendered_hns(&readings, burst) {
        println!("render clock to raw: {:.1} ms", (raw.time_hns(ro) - r) / 10_000.0);
        println!("render clock to processed: {:.1} ms", (processed.time_hns(po) - r) / 10_000.0);
        match own.as_ref().map(|o| (o, o.onset())) {
            Ok((o, Some(so))) => println!("render clock to own-process loopback: {:.1} ms", (o.time_hns(so) - r) / 10_000.0),
            Ok((_, None)) => println!("own-process loopback: burst not found"),
            Err(e) => println!("own-process loopback failed: {e}"),
        }
    }
    for (label, r, o) in [("raw", &raw, ro), ("processed", &processed, po)] {
        println!(
            "{label:>9}: burst peak {:6.1} dBFS | -40 dBFS tone RMS {:6.1} dBFS | noise RMS {:6.1} dBFS",
            db(peak(r.window(o, 0.0, 0.3))),
            db(rms(r.window(o, 1.1, 0.8))),
            db(rms(r.window(o, 2.7, 0.6))),
        );
    }
    ExitCode::SUCCESS
}
