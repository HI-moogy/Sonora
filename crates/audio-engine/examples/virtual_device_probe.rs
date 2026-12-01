//! Checks Sonora's own output devices (its virtual audio driver's "Sonora -
//! Game" etc.): lists them, then plays a tone into each in turn while
//! recording all of them, as Sonora records a channel's device. The tone
//! should be heard on the device it was played on, at the level it was
//! played, and nowhere else. Run it where the driver is installed (the
//! test VM), never needed on a PC without it.
//!
//! `mixer` checks the mixer with them, its Game channel playing on
//! "Sonora - Aux" (which no channel records here) so what it plays can be
//! recorded: a tone played on "Sonora - Game" should come out of the Game
//! channel; then an app (a child playing a tone on its default output,
//! started on "Sonora - Chat") added to Game with the EQ on should move to
//! "Sonora - Game" once it opens its sound again, be heard through the
//! channel and no longer on Chat, and go back to Chat once removed.
//!
//! Usage: virtual_device_probe [mixer]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use audio_engine::loopback::standard_format;
use audio_engine::render::open_render_client_for_device;
use audio_engine::virtual_devices::{virtual_devices, VirtualDevice};
use audio_engine::{app_output, ComGuard, EqBand, Mixer, DEFAULT_EQ_BANDS};
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

const RATE: f32 = 48_000.0;
const AMPLITUDE: f32 = 0.25;
const TONE: Duration = Duration::from_millis(1500);
/// A packet is "the tone" from this level on (well below its 0.25 peak).
const HEARD: f32 = 0.05;

struct Recording {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    samples: Vec<f32>,
    /// When the first sample at least [`HEARD`] arrived.
    first_heard: Option<Instant>,
}

impl Recording {
    fn start(device: &VirtualDevice) -> windows::core::Result<Self> {
        let format = standard_format();
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let id: Vec<u16> = device.id.encode_utf16().chain([0]).collect();
            let endpoint = enumerator.GetDevice(PCWSTR(id.as_ptr()))?;
            let client: IAudioClient = endpoint.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                2_000_000,
                0,
                &format,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self { client, capture, samples: Vec::new(), first_heard: None })
        }
    }

    fn read(&mut self) -> windows::core::Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let packet = std::slice::from_raw_parts(data as *const f32, frames as usize * 2);
                if self.first_heard.is_none() && packet.iter().any(|s| s.abs() >= HEARD) {
                    self.first_heard = Some(Instant::now());
                }
                self.samples.extend_from_slice(packet);
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }

    fn peak(&self) -> f32 {
        self.samples.iter().fold(0.0, |peak, s| peak.max(s.abs()))
    }

    /// Roughly the tone's pitch, from how often the left channel crosses zero.
    fn pitch(&self) -> f32 {
        let left: Vec<f32> = self.samples.iter().step_by(2).copied().filter(|s| s.abs() > 1e-6).collect();
        let crossings = left.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        crossings as f32 / 2.0 / (left.len().max(1) as f32 / RATE)
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn play_tone(device: &VirtualDevice, pitch: f32, recordings: &mut [Recording]) -> windows::core::Result<Instant> {
    let format = standard_format();
    let (client, render) = open_render_client_for_device(Some(&device.id), &format)?;
    let capacity = unsafe { client.GetBufferSize()? };
    let mut phase = 0.0f32;
    let mut started = None;
    let begin = Instant::now();
    while begin.elapsed() < TONE {
        let free = capacity - unsafe { client.GetCurrentPadding()? };
        if free > 0 {
            unsafe {
                let buffer = render.GetBuffer(free)?;
                let out = std::slice::from_raw_parts_mut(buffer as *mut f32, free as usize * 2);
                for frame in out.as_chunks_mut::<2>().0 {
                    let s = AMPLITUDE * phase.sin();
                    phase = (phase + std::f32::consts::TAU * pitch / RATE) % std::f32::consts::TAU;
                    frame[0] = s;
                    frame[1] = s;
                }
                render.ReleaseBuffer(free, 0)?;
            }
        }
        if started.is_none() {
            unsafe { client.Start()? };
            started = Some(Instant::now());
        }
        for recording in recordings.iter_mut() {
            recording.read()?;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    unsafe { client.Stop()? };
    // What's still on its way through.
    let drain = Instant::now();
    while drain.elapsed() < Duration::from_millis(300) {
        for recording in recordings.iter_mut() {
            recording.read()?;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(started.unwrap_or(begin))
}

/// The device's volume and mute in Windows, which its recording comes after.
fn volume_of(device: &VirtualDevice) -> String {
    let read = || -> windows::core::Result<String> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let id: Vec<u16> = device.id.encode_utf16().chain([0]).collect();
            let volume: IAudioEndpointVolume = enumerator.GetDevice(PCWSTR(id.as_ptr()))?.Activate(CLSCTX_ALL, None)?;
            let level = volume.GetMasterVolumeLevelScalar()?;
            let muted = volume.GetMute()?.as_bool();
            Ok(format!("volume {:.0}%{}", level * 100.0, if muted { ", muted" } else { "" }))
        }
    };
    read().unwrap_or_else(|error| format!("volume unknown: {error}"))
}

/// The loudest each of `devices` plays over `seconds`.
fn peaks(devices: &[&VirtualDevice], seconds: f32) -> windows::core::Result<Vec<f32>> {
    let mut recordings = devices.iter().map(|device| Recording::start(device)).collect::<windows::core::Result<Vec<_>>>()?;
    let begin = Instant::now();
    while begin.elapsed().as_secs_f32() < seconds {
        std::thread::sleep(Duration::from_millis(5));
        for recording in &mut recordings {
            recording.read()?;
        }
    }
    Ok(recordings.iter().map(Recording::peak).collect())
}

/// Child: plays a 440 Hz tone on its default output, opening it again every
/// second (as an app opens its sound again), until killed.
fn child() -> windows::core::Result<()> {
    let format = standard_format();
    loop {
        let (client, render): (IAudioClient, IAudioRenderClient) = unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IAudioClient = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 2_000_000, 0, &format, None)?;
            (client.clone(), client.GetService()?)
        };
        let capacity = unsafe { client.GetBufferSize()? };
        let mut phase = 0.0f32;
        let begin = Instant::now();
        unsafe { client.Start()? };
        while begin.elapsed() < Duration::from_secs(1) {
            let free = capacity - unsafe { client.GetCurrentPadding()? };
            if free > 0 {
                unsafe {
                    let out = std::slice::from_raw_parts_mut(render.GetBuffer(free)? as *mut f32, free as usize * 2);
                    for frame in out.as_chunks_mut::<2>().0 {
                        frame.fill(AMPLITUDE * phase.sin());
                        phase = (phase + std::f32::consts::TAU * 440.0 / RATE) % std::f32::consts::TAU;
                    }
                    render.ReleaseBuffer(free, 0)?;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        unsafe { client.Stop()? };
    }
}

/// The child playing a tone: stopped, and its output given back, however
/// the check ends.
struct ChildApp(std::process::Child);

impl Drop for ChildApp {
    fn drop(&mut self) {
        let _ = app_output::set(self.0.id(), None);
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn mixer_check(devices: &[VirtualDevice]) -> windows::core::Result<usize> {
    let find = |channel: &str| devices.iter().find(|device| device.channel == channel).expect("Game, Chat and Aux");
    let (game, chat, aux) = (find("Game"), find("Chat"), find("Aux"));
    let mut failures = 0;
    let mut check = |ok: bool, what: String| {
        failures += usize::from(!ok);
        println!("  {} {what}", if ok { "ok  " } else { "FAIL" });
    };

    let mixer = Mixer::start().expect("mixer");
    mixer.ensure_bus("Game");
    mixer.set_bus_device("Game", Some(aux.id.clone()));
    let begin = Instant::now();
    while !mixer.channel_devices().contains_key("Game") && begin.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("mixer: channels record {:?}", mixer.channel_devices());
    check(mixer.channel_devices().get("Game") == Some(&game.id), "Game records Sonora - Game".into());

    println!("a tone played on Sonora - Game, the Game channel playing on Sonora - Aux:");
    let mut recordings = vec![Recording::start(aux)?];
    let started = play_tone(game, 440.0, &mut recordings)?;
    let heard = &recordings[0];
    let latency = heard.first_heard.map(|at| at.saturating_duration_since(started).as_millis());
    check(
        (heard.peak() - AMPLITUDE).abs() < 0.03 && (heard.pitch() - 440.0).abs() < 22.0,
        format!("heard from the channel: peak {:.4}, pitch {:.0} Hz, first {latency:?} ms after it started", heard.peak(), heard.pitch()),
    );

    println!("an app added to Game with the EQ on:");
    mixer.set_bus_eq_band("Game", 2, EqBand { gain_db: 3.0, ..DEFAULT_EQ_BANDS[2] });
    let app = ChildApp(
        Command::new(std::env::current_exe().expect("own path")).arg("child").stdin(Stdio::null()).spawn().expect("child"),
    );
    std::thread::sleep(Duration::from_millis(300));
    app_output::set(app.0.id(), Some(&chat.id))?;
    std::thread::sleep(Duration::from_millis(1500));
    let before = peaks(&[chat, aux], 1.0)?;
    check(before[0] > 0.05 && before[1] < 1e-3, format!("before: on Chat (peak {:.4}), not through Game ({:.4})", before[0], before[1]));
    let id = mixer.add_source(app.0.id(), "probe child", "Game").expect("add the app");
    let mut moved = false;
    for second in 1..=6 {
        let window = peaks(&[chat, aux], 1.0)?;
        let source = mixer.sources().into_iter().find(|source| source.id == id);
        let pointed = app_output::get(app.0.id())?;
        println!(
            "    {second} s: Chat {:.4}, through Game {:.4}, direct {:?}, pointed at Game: {}",
            window[0],
            window[1],
            source.map(|source| source.direct),
            pointed.as_deref() == Some(game.id.as_str())
        );
        moved = window[1] > 0.05 && window[0] < 1e-3;
        if moved && second >= 3 {
            break;
        }
    }
    check(moved, "moved to Sonora - Game: heard through the channel, no longer on Chat".into());
    mixer.remove_source(id);
    std::thread::sleep(Duration::from_millis(2500));
    let after = peaks(&[chat, aux], 1.0)?;
    let pointed = app_output::get(app.0.id())?;
    check(
        pointed.as_deref() == Some(chat.id.as_str()) && after[0] > 0.05,
        format!("removed: back on Chat (peak {:.4}, pointed back: {})", after[0], pointed.as_deref() == Some(chat.id.as_str())),
    );
    Ok(failures)
}

fn main() -> windows::core::Result<()> {
    let _com = ComGuard::init().expect("COM");
    if std::env::args().nth(1).as_deref() == Some("child") {
        return child();
    }
    let devices = virtual_devices()?;
    println!("Sonora's devices: {}", devices.len());
    for device in &devices {
        println!("  {:5} {}  {}  ({})", device.channel, device.name, device.id, volume_of(device));
    }
    if devices.is_empty() {
        println!("none: is the driver installed?");
        std::process::exit(1);
    }

    if std::env::args().nth(1).as_deref() == Some("mixer") {
        let failures = mixer_check(&devices)?;
        println!("{}", if failures == 0 { "all ok" } else { "some failed" });
        std::process::exit(i32::from(failures > 0));
    }

    let mut failures = 0;
    for (index, played_on) in devices.iter().enumerate() {
        let pitch = 300.0 + 200.0 * index as f32;
        let mut recordings = devices.iter().map(Recording::start).collect::<windows::core::Result<Vec<_>>>()?;
        let started = play_tone(played_on, pitch, &mut recordings)?;
        println!("tone of {pitch} Hz into {}:", played_on.channel);
        for (device, recording) in devices.iter().zip(&recordings) {
            let peak = recording.peak();
            let should_hear = device.id == played_on.id;
            let ok = if should_hear {
                (peak - AMPLITUDE).abs() < 0.02 && (recording.pitch() - pitch).abs() < pitch * 0.05
            } else {
                peak < 1e-4
            };
            failures += usize::from(!ok);
            let after = recording
                .first_heard
                .map(|at| format!(", first heard {} ms after it started", at.saturating_duration_since(started).as_millis()))
                .unwrap_or_default();
            println!(
                "  {} {:5} peak {:.4}, pitch {:.0} Hz, {:.2} s recorded{}",
                if ok { "ok  " } else { "FAIL" },
                device.channel,
                peak,
                recording.pitch(),
                recording.samples.len() as f32 / 2.0 / RATE,
                after
            );
        }
    }
    println!("{}", if failures == 0 { "all ok" } else { "some failed" });
    std::process::exit(i32::from(failures > 0));
}
