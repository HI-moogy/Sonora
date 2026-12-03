//! Capturing one app's audio on Windows: process loopback of the app (and
//! its helper processes). Routed through the mixer, the app's own sessions
//! are turned down so only the mixer's copy is heard (see
//! [`crate::session_volume`]). When nothing needs the mixer, the app is
//! instead pointed at its channel's device and, once Windows shows it
//! playing there, plays direct: its sessions get the channel's volume and
//! the capture only feeds meters and clips (see [`crate::mixer::RoutePlan`]).
//! With Sonora's driver, an app the mixer processes is instead pointed at
//! its channel's own device, at its own volume, and once it plays there
//! the capture only feeds its meter: the mixer hears it in the device's
//! recording.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use windows::core::Result;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::com::{ComGuard, ProAudioThread};
use crate::devices::default_output_device_id;
use crate::loopback::{activate_process_loopback_client, per_app_capture_supported, standard_format};
use crate::mixer::{SourceInner, CHANNELS, MAX_BUFFERED_SAMPLES};
use crate::process_tree::ProcessTree;
use crate::process_watch::ProcessWatch;
use crate::session_volume::{self, OwnedSession, ROUTED_BOOST, ROUTED_VOLUME};

const CAPTURE_BUFFER_DURATION_100NS: i64 = 2_000_000;
/// How often a routed app's known sessions are checked and turned down
/// again if something (the app, the Windows mixer) turned them back up.
/// Cheap: reads each known session's volume.
const ROUTE_ENFORCE_INTERVAL: Duration = Duration::from_millis(100);
/// How often an app's audio processes and sessions are looked up again,
/// since apps create sessions and helper processes as they go (see
/// [`crate::process_tree`]). Costly: walks every session on every device
/// and the process list (~17 ms measured), so it runs far less often
/// than enforcement.
const APP_RESCAN_INTERVAL: Duration = Duration::from_secs(3);
/// How soon after the last look-up to look again when the captured audio
/// shows a session that isn't turned down yet (e.g. a new browser tab).
const APP_RESCAN_SOON: Duration = Duration::from_millis(500);
/// A turned-down app can't produce samples above `ROUTED_VOLUME` times its
/// own peak; apps with hot float output can exceed full scale a little, so
/// allow this much before treating a packet as not turned down.
const ROUTED_HEADROOM: f32 = 2.0;
/// After capturing audio that wasn't turned down despite every session
/// reading back as turned down (audio we can't reach, e.g. a child process),
/// don't boost again for this long.
const BOOST_BLOCK: Duration = Duration::from_secs(2);
/// How often an app Sonora can't capture is metered from Windows' own
/// meter.
const UNCAPTURED_METER_INTERVAL: Duration = Duration::from_millis(20);
/// How often an app pointed at its channel's device is looked up again
/// while it hasn't moved there yet: its new session there is how Sonora
/// sees that it has.
const MOVE_RESCAN_INTERVAL: Duration = Duration::from_secs(1);

/// A started process-loopback capture of one process (and its descendants).
struct LoopbackCapture {
    pid: u32,
    client: IAudioClient,
    service: IAudioCaptureClient,
    event: HANDLE,
}

impl LoopbackCapture {
    fn start(pid: u32) -> Result<Self> {
        let client = activate_process_loopback_client(pid)?;
        let event = unsafe { CreateEventW(None, false, false, None)? };
        let started = (|| -> Result<IAudioCaptureClient> {
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    CAPTURE_BUFFER_DURATION_100NS,
                    0,
                    &standard_format(),
                    None,
                )?;
                client.SetEventHandle(event)?;
                let service: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                Ok(service)
            }
        })();
        match started {
            Ok(service) => Ok(Self {
                pid,
                client,
                service,
                event,
            }),
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(event);
                }
                Err(error)
            }
        }
    }
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

/// What makes up an app's audio right now (see [`crate::process_tree`]).
struct AppAudio {
    /// The app and its helper processes that own audio sessions.
    processes: HashSet<u32>,
    /// The process to capture the app's audio from.
    target: u32,
    /// Every audio session of `processes`.
    sessions: Vec<OwnedSession>,
}

/// Looks up app `pid`'s audio in one pass over the sessions. Falls back to
/// just `pid` if the process list can't be read.
fn app_audio(pid: u32) -> AppAudio {
    let all = session_volume::all_sessions().unwrap_or_default();
    let owners: HashSet<u32> = all.iter().map(|session| session.pid).collect();
    let (processes, target) = match ProcessTree::snapshot() {
        Ok(tree) => (
            tree.app_audio_processes(pid, &owners),
            tree.capture_target(pid, &owners),
        ),
        Err(_) => (HashSet::from([pid]), pid),
    };
    let sessions = all
        .into_iter()
        .filter(|session| processes.contains(&session.pid))
        .collect();
    AppAudio {
        processes,
        target,
        sessions,
    }
}

/// Whether the app plays on `device` (`None`: Windows' default output), as
/// its sessions show: while `already` counted so, it stays so unless it
/// plays on another device; otherwise it becomes so once it plays on that
/// device and nowhere else. An app that's gone quiet keeps its route.
fn plays_on(sessions: &[OwnedSession], device: Option<&str>, already: bool) -> bool {
    let target = match device {
        Some(id) => id.to_string(),
        None => match default_output_device_id() {
            Ok(id) => id,
            Err(_) => return false,
        },
    };
    plays_only_on(sessions.iter().map(|session| (session.device.as_str(), session.is_playing())), &target, already)
}

/// [`plays_on`] for sessions given as their device and whether they play.
fn plays_only_on<'a>(sessions: impl IntoIterator<Item = (&'a str, bool)>, target: &str, already: bool) -> bool {
    let (mut there, mut elsewhere) = (false, false);
    for (device, _) in sessions.into_iter().filter(|&(_, playing)| playing) {
        if device == target {
            there = true;
        } else {
            elsewhere = true;
        }
    }
    !elsewhere && (already || there)
}

/// Runs entirely on its own OS thread: initializes this thread's own COM
/// apartment, starts capturing app `pid`'s audio, reports the outcome over
/// `ready_tx`, then (on success) captures until `source.stop` is set. COM
/// interface pointers are never moved across threads — each thread that
/// uses them creates and owns them itself. Stops early, marking the source
/// exited, once the app closes.
pub(crate) fn run_capture_thread(pid: u32, source: Arc<SourceInner>, ready_tx: mpsc::Sender<Result<()>>) {
    let _com = match ComGuard::init() {
        Ok(com) => com,
        Err(error) => {
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let _pro_audio = ProAudioThread::join();

    let app = app_audio(pid);
    // Without per-app capture (Windows 10) the app can only play direct:
    // nothing is captured, and it's never turned down.
    let mut capture = if per_app_capture_supported() {
        match LoopbackCapture::start(app.target) {
            Ok(capture) => Some(capture),
            Err(error) => {
                let _ = ready_tx.send(Err(error));
                return;
            }
        }
    } else {
        None
    };
    let _ = ready_tx.send(Ok(()));
    let watch = ProcessWatch::open(pid);
    let mut found = Some(app);
    let mut sessions = Vec::new();
    let mut last_scan = Instant::now();
    let mut next_scan = last_scan + APP_RESCAN_INTERVAL;

    // Apps create new sessions as they go, which start at full volume, so
    // keep turning every session down. The capture is only boosted while
    // every session reads back as turned down; boosting audio that isn't
    // would make it 10,000x too loud.
    let mut last_routed = Instant::now() - ROUTE_ENFORCE_INTERVAL;
    let mut all_routed = false;
    // Playing on the silent output, at full volume (see `RoutePlan::park`).
    let mut parked = false;
    // Playing on its channel's own Sonora device, at its own volume (see
    // `RoutePlan::channel_device`): the device's recording carries it.
    let mut on_channel = false;
    let mut boost_blocked_until = Instant::now();
    let mut boosted = Vec::new();
    // The device Sonora last pointed the app's processes at (`Some(None)`:
    // gave them back their own), so it's only done when that changes.
    let mut pointed: Option<Option<String>> = None;
    // Playing straight on its channel's device (see `crate::mixer::RoutePlan`).
    let mut direct = false;

    while !source.stop.load(Ordering::Relaxed) {
        if found.is_none() && Instant::now() >= next_scan {
            found = Some(app_audio(pid));
        }
        if let Some(app) = found.take() {
            // Keep the old capture if the new one can't start.
            if capture.as_ref().is_some_and(|capture| app.target != capture.pid) {
                if let Ok(new_capture) = LoopbackCapture::start(app.target) {
                    capture = Some(new_capture);
                }
            }
            let mut routed = source.routed.lock().unwrap();
            if source.stop.load(Ordering::Relaxed) {
                break;
            }
            // Give back processes that stopped being part of the app.
            let gone: HashSet<u32> = routed.difference(&app.processes).copied().collect();
            if !gone.is_empty() {
                session_volume::unroute(&gone);
            }
            session_volume::record_originals(&app.sessions);
            // New processes are pointed too.
            if *routed != app.processes {
                pointed = None;
            }
            *routed = app.processes;
            sessions = app.sessions;
            last_scan = Instant::now();
            next_scan = last_scan + APP_RESCAN_INTERVAL;
            last_routed = Instant::now() - ROUTE_ENFORCE_INTERVAL;
        }
        if last_routed.elapsed() >= ROUTE_ENFORCE_INTERVAL {
            let mut routed = source.routed.lock().unwrap();
            if source.stop.load(Ordering::Relaxed) {
                break;
            }
            if watch.as_ref().is_some_and(ProcessWatch::exited) {
                // Closed. Helper processes can outlive it: they get their
                // own output back.
                session_volume::unroute(&routed);
                routed.clear();
                source.exited.store(true, Ordering::Relaxed);
                break;
            }
            let plan = source.plan.lock().unwrap().clone();
            // Where it's moved instead of being turned down: its channel's
            // own Sonora device, or the silent output.
            let moved_to = if plan.direct { None } else { plan.channel_device.as_deref().or(plan.park.as_deref()) };
            // Point the app at its channel's device, or there, or give it
            // back its own.
            let wanted = if plan.direct { plan.device.clone() } else { moved_to.map(str::to_string) };
            if pointed.as_ref() != Some(&wanted) {
                session_volume::point(&routed, wanted.as_deref());
                pointed = Some(wanted);
            }
            // Uncaptured, it's under the channel's volume wherever it plays:
            // it moves when it opens its audio again. Moved, it plays as it
            // is, where it is, at the channel's volume, until it plays
            // there and nowhere else: turned down meanwhile, its capture
            // would need a boost that a stream newly at full volume there
            // would get too, and what it still plays elsewhere would be
            // turned down unboosted. Discord sharing the whole screen
            // records every output something plays on, the silent one
            // included, while the call still plays on yours.
            let now_direct = match moved_to {
                Some(target) if capture.is_some() || plan.channel_device.is_some() => {
                    !plays_on(&sessions, Some(target), false)
                }
                _ => plan.direct && (capture.is_none() || plays_on(&sessions, plan.device.as_deref(), direct)),
            };
            if now_direct != direct {
                direct = now_direct;
                session_volume::mark_direct(&sessions, direct);
                // What's queued was captured the other way.
                source.samples.lock().unwrap().clear();
                source.direct.store(direct, Ordering::Relaxed);
                if !direct && capture.is_none() && plan.channel_device.is_none() {
                    // Nothing could play it turned down: give it back its own.
                    session_volume::unroute(&routed);
                }
            }
            let now_on_channel = !direct && plan.channel_device.is_some();
            if now_on_channel != on_channel {
                on_channel = now_on_channel;
                // What's queued was played, not just metered (or the reverse).
                source.samples.lock().unwrap().clear();
                source.on_channel_device.store(on_channel, Ordering::Relaxed);
            }
            parked = plan.park.is_some() && !direct;
            if direct {
                session_volume::set_volume(&sessions, plan.volume);
                all_routed = false;
            } else if let Some(own_device) = plan.channel_device.as_deref() {
                session_volume::park(&sessions, own_device, plan.app_volume);
                all_routed = false;
            } else if capture.is_some() {
                all_routed = match plan.park.as_deref() {
                    Some(silent) => session_volume::park(&sessions, silent, 1.0),
                    None => session_volume::enforce(&sessions),
                };
            }
            if plan.direct || (moved_to.is_some() && direct) {
                // Pointed somewhere: look for it playing there sooner.
                next_scan = next_scan.min(last_scan + MOVE_RESCAN_INTERVAL);
            }
            last_routed = Instant::now();
        }

        let Some(capture) = capture.as_ref() else {
            // Nothing captured: Windows' own meter shows it playing.
            std::thread::sleep(UNCAPTURED_METER_INTERVAL);
            if direct || on_channel {
                source.report_level(sessions.iter().map(OwnedSession::peak).fold(0.0, f32::max));
            }
            continue;
        };
        let wait_result = unsafe { WaitForSingleObject(capture.event, 100) };
        if wait_result != WAIT_OBJECT_0 {
            continue;
        }

        loop {
            let packet_size = match unsafe { capture.service.GetNextPacketSize() } {
                Ok(size) => size,
                Err(_) => break,
            };
            if packet_size == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut num_frames = 0u32;
            let mut flags = 0u32;
            if unsafe {
                capture
                    .service
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            }
            .is_err()
            {
                break;
            }

            if num_frames > 0 && !data_ptr.is_null() {
                let samples = unsafe {
                    std::slice::from_raw_parts(
                        data_ptr as *const f32,
                        num_frames as usize * CHANNELS,
                    )
                };
                // A direct app's audio is at its own volume, a parked one's
                // at full volume, and one on its channel's device is only
                // metered: nothing to boost.
                let gain = if direct || parked || on_channel {
                    1.0
                } else {
                    let raw_peak = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
                    let turned_down = raw_peak <= ROUTED_VOLUME * ROUTED_HEADROOM;
                    if all_routed && !turned_down {
                        // Louder than a turned-down app can be: some of its
                        // audio isn't turned down, likely a session we
                        // haven't found yet. Don't boost; look for it soon.
                        boost_blocked_until = Instant::now() + BOOST_BLOCK;
                        next_scan = next_scan.min(last_scan + APP_RESCAN_SOON);
                    }
                    if all_routed && turned_down && Instant::now() >= boost_blocked_until {
                        ROUTED_BOOST
                    } else {
                        1.0
                    }
                };
                boosted.clear();
                boosted.extend(samples.iter().map(|&s| s * gain));

                let mut buffer = source.samples.lock().unwrap();
                buffer.extend(boosted.iter().copied());
                while buffer.len() > MAX_BUFFERED_SAMPLES {
                    buffer.pop_front();
                }
            }
            unsafe {
                let _ = capture.service.ReleaseBuffer(num_frames);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADSET: &str = "headset";
    const SILENT: &str = "silent output";
    const CABLE: &str = "cable";

    #[test]
    fn an_app_moved_to_the_silent_output_counts_once_it_plays_only_there() {
        assert!(!plays_only_on([(HEADSET, true)], SILENT, false), "it still plays where it was");
        assert!(plays_only_on([(SILENT, true), (HEADSET, false)], SILENT, false));
        assert!(!plays_only_on([(SILENT, false)], SILENT, false), "quiet, it hasn't shown where it plays");
    }

    /// Measured: Discord sharing the whole screen records each output
    /// something plays on, which shows as Discord playing on the silent
    /// output and the virtual cable, while the call plays on the headset.
    /// Counted as moved, the call was turned down and went silent.
    #[test]
    fn an_app_recording_the_silent_output_while_it_plays_elsewhere_has_not_moved() {
        let sharing = [(HEADSET, true), (SILENT, true), (CABLE, true)];
        assert!(!plays_only_on(sharing, SILENT, false));
        assert!(!plays_only_on(sharing, SILENT, true), "nor stays moved");
    }

    #[test]
    fn a_direct_app_stays_direct_while_quiet_and_not_once_it_plays_elsewhere() {
        assert!(plays_only_on([(HEADSET, false)], HEADSET, true));
        assert!(!plays_only_on([(HEADSET, true), (CABLE, true)], HEADSET, true));
    }
}
