//! Sonora's own output devices ("Sonora - Game", "- Chat", "- Media",
//! "- Aux"), which its virtual audio driver adds: an app playing on one is
//! heard through that channel, like SteelSeries Sonar's devices.

use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};

use windows::core::Result;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    eRender, IAudioCaptureClient, IAudioClient, IDeviceTopology, IMMDevice, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::com::{ComGuard, ProAudioThread};
use crate::devices::{endpoint, endpoint_id, enumerator, friendly_name};
use crate::loopback::standard_format;
use crate::mixer::{SourceInner, CHANNELS, MAX_BUFFERED_SAMPLES};

const CAPTURE_BUFFER_DURATION_100NS: i64 = 2_000_000;
/// How long to wait for the device to say it has audio before looking
/// anyway: a recording of an output isn't always told (and gets nothing
/// at all while nothing plays there).
const POLL_MS: u32 = 10;

/// The channels the driver has a device for, by the name of the driver's
/// topology filter behind each one (its KSNAME, lowercased as Windows
/// gives it back in the filter's device path).
const CHANNEL_FILTERS: [(&str, &str); 4] = [
    ("Game", "topologygame"),
    ("Chat", "topologychat"),
    ("Media", "topologymedia"),
    ("Aux", "topologyaux"),
];

/// One of Sonora's own output devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualDevice {
    /// The channel it feeds: "Game", "Chat", "Media" or "Aux".
    pub channel: &'static str,
    /// Its id, as the device lists give it.
    pub id: String,
    /// Its name in Windows ("Sonora - Game (Sonora Virtual Audio Device)"),
    /// which you can change in Windows' sound settings.
    pub name: String,
}

/// Sonora's own output devices that are installed and on, in channel order.
/// Empty without the driver.
pub fn virtual_devices() -> Result<Vec<VirtualDevice>> {
    let mut found = Vec::new();
    unsafe {
        let collection = enumerator()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..collection.GetCount()? {
            let Ok(device) = collection.Item(i) else { continue };
            let Some(channel) = filter_path(&device).as_deref().and_then(channel_of_filter) else {
                continue;
            };
            let Ok(id) = endpoint_id(&device) else { continue };
            let name = friendly_name(&device).unwrap_or_else(|| format!("Sonora - {channel}"));
            found.push(VirtualDevice { channel, id, name });
        }
    }
    found.sort_by_key(|device| CHANNEL_FILTERS.iter().position(|(channel, _)| *channel == device.channel));
    Ok(found)
}

/// The channel a topology filter's device path belongs to, if it's one of
/// Sonora's: the path ends with the filter's name, like
/// `\\?\root#media#0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\topologygame`.
fn channel_of_filter(path: &str) -> Option<&'static str> {
    let reference = path.rsplit('\\').next()?;
    CHANNEL_FILTERS
        .iter()
        .find(|(_, filter)| reference.eq_ignore_ascii_case(filter))
        .map(|(channel, _)| *channel)
}

/// The device path of the driver filter behind an output device: what its
/// one connector connects to.
fn filter_path(device: &IMMDevice) -> Option<String> {
    unsafe {
        let topology: IDeviceTopology = device.Activate(CLSCTX_ALL, None).ok()?;
        let connector = topology.GetConnector(0).ok()?;
        let path = connector.GetDeviceIdConnectedTo().ok()?;
        let text = path.to_string().ok();
        CoTaskMemFree(Some(path.0 as *const _));
        text
    }
}

/// A started recording of everything played on an output device.
struct DeviceRecording {
    client: IAudioClient,
    service: IAudioCaptureClient,
    event: HANDLE,
}

impl DeviceRecording {
    fn start(device_id: &str) -> Result<Self> {
        let client: IAudioClient = unsafe { endpoint(Some(device_id), eRender)?.Activate(CLSCTX_ALL, None)? };
        let event = unsafe { CreateEventW(None, false, false, None)? };
        let started = (|| unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                CAPTURE_BUFFER_DURATION_100NS,
                0,
                &standard_format(),
                None,
            )?;
            client.SetEventHandle(event)?;
            let service: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(service)
        })();
        match started {
            Ok(service) => Ok(Self { client, service, event }),
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(event);
                }
                Err(error)
            }
        }
    }

    /// Queues everything recorded since last time on `source`. An error
    /// means the device is gone.
    fn read_into(&self, source: &SourceInner) -> Result<()> {
        unsafe {
            while self.service.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.service.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let count = frames as usize * CHANNELS;
                {
                    let mut buffer = source.samples.lock().unwrap();
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        buffer.extend(std::iter::repeat_n(0.0, count));
                    } else {
                        buffer.extend(std::slice::from_raw_parts(data as *const f32, count));
                    }
                    let excess = buffer.len().saturating_sub(MAX_BUFFERED_SAMPLES);
                    buffer.drain(..excess);
                }
                self.service.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for DeviceRecording {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

/// Runs on its own thread: records everything apps play on one of Sonora's
/// devices into `source` (its channel's), reporting over `ready_tx` whether
/// it started, until `source.stop` is set. Marks the source exited if the
/// device goes away, for the mixer to start again once it's back.
pub(crate) fn run_device_recording(device_id: String, source: Arc<SourceInner>, ready_tx: mpsc::Sender<Result<()>>) {
    let _com = match ComGuard::init() {
        Ok(com) => com,
        Err(error) => {
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let _pro_audio = ProAudioThread::join();
    let recording = match DeviceRecording::start(&device_id) {
        Ok(recording) => recording,
        Err(error) => {
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let _ = ready_tx.send(Ok(()));
    while !source.stop.load(Ordering::Relaxed) {
        unsafe {
            WaitForSingleObject(recording.event, POLL_MS);
        }
        if recording.read_into(&source).is_err() {
            source.exited.store(true, Ordering::Relaxed);
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_path_names_its_channel() {
        let path = r"\\?\ROOT#MEDIA#0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\TopologyGame";
        assert_eq!(channel_of_filter(path), Some("Game"));
        assert_eq!(channel_of_filter(&path.to_lowercase().replace("game", "aux")), Some("Aux"));
    }

    #[test]
    fn other_drivers_filters_are_not_sonoras() {
        for path in [
            r"\\?\ROOT#MEDIA#0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\TopologySpeaker",
            r"\\?\HDAUDIO#FUNC_01&VEN_10EC#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\ehdmitopo",
            r"\\?\ROOT#MEDIA#0000#{6994ad04-93ef-11d0-a3cc-00a0c9223196}\NotTopologyGame",
            "",
        ] {
            assert_eq!(channel_of_filter(path), None, "{path}");
        }
    }
}
