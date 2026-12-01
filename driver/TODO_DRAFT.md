# Sonora's virtual audio driver: status

## What it is

A fork of Microsoft's SysVAD sample (`audio/sysvad` in
`microsoft/Windows-driver-samples`, nested repo `driver/windows-driver-samples`)
that adds four playback devices, **Sonora - Game / Chat / Media / Aux (Sonora
Virtual Audio Device)**, like SteelSeries Sonar's "SteelSeries Sonar - Gaming".
An app playing on one is heard through that Sonora channel: Sonora records
the device and plays it through the channel's EQ and volume to the channel's
real output.

## Status (2026-11-30): works in the test VM

Verified in the VM with `crates/audio-engine/examples/virtual_device_probe.rs`:

- The four devices show in Windows with their own names. No other devices
  (the sample's fake microphones are gone).
- A tone played into each device is recorded from that device at exactly the
  level and pitch played, and from no other.
- `virtual_device_probe mixer`: a tone played on "Sonora - Game" comes out of
  the Game channel (~58 ms later, the mixer's usual delay); an app added to
  Game with the EQ on is pointed at "Sonora - Game", moves there once it opens
  its sound again (~1 s in the probe), is heard through the channel with the
  EQ, no longer on its old device; removed, it goes back.

Not verified: the Sonora app itself (UI) in the VM, a real game, Windows 10,
long runs, device removal while playing.

## How Sonora uses it (crates/audio-engine)

- `virtual_devices.rs` finds the devices by the driver filter behind each
  endpoint (`IDeviceTopology` connector → filter path ending
  `\topologygame` etc.), so renaming them in Windows changes nothing.
  Endpoint ids change every reinstall: never remember them.
- The mixer records each channel's device (WASAPI loopback of the endpoint)
  into its bus (`watch_own_devices`, every 2 s), and never plays a channel on
  a recorded device. When Windows' default output is one, "System default"
  plays on the last real default instead (`OwnDevices::default_output`).
- An app whose channel needs processing (EQ on) is pointed at the channel's
  device at its own volume (`RoutePlan::channel_device`) instead of being
  turned down; its own capture then only feeds its meter. Flat channels still
  play apps direct on the real device (no added delay); an app above 100%
  still goes the old way (turned down and boosted). Windows 10 gets the EQ
  this way too.
- The app hides Sonora's devices from output pickers and says in each
  channel's panel that apps can pick its device.

## Driver changes that matter

- `common.h`: `eGame/Chat/Media/AuxRenderDevice`.
- `minwavert.h` `IsRenderDevice()`: lists the four. Without them the miniport
  set them up as capture devices with no render stream slots and every
  stream failed with AUDCLNT_E_DEVICE_IN_USE.
- `virtualwavtable.h`: one format (48 kHz/16-bit/stereo), System + Bridge
  pins only (the RENDER3 layout, as the Bluetooth speaker's), **no loopback
  pin**: Windows' audio engine then records the endpoint from its own mix.
  The October draft's loopback pin copied from the render stream's DMA
  buffer in the driver; it recorded silence, could use a freed stream, and is
  reverted (`minwavert*.cpp` are stock again).
- `virtualtoptable.h`: each endpoint's LINEOUT pin carries its own name GUID
  (INF `MediaCategories`) and the category **KSNODETYPE_HEADPHONES**: Windows
  names every speaker-category endpoint "Speakers" and ignores its name
  (documented under `IPinName::GetPinName`).
- `adapter.cpp`: no capture filters (the sample's mics only played a tone).
- `ComponentizedAudioSample.inx`: device "Sonora Virtual Audio Device",
  provider/manufacturer "Sonora", endpoint names "Sonora - Game" etc.

## Still to do

1. **Signing** (the blocker for friends): Windows only loads it with an
   attestation-signed package (EV certificate + Partner Center). Test-signing
   mode breaks Vanguard, EasyAntiCheat and BattlEye. Undecided.
2. Its own hardware id (`Root\sysvad_ComponentizedAudioSample` now) and an
   installer; drop the sample leftovers from the INF (keyword detector COM
   class, APO DLLs, MIDI strings).
3. Quitting Sonora leaves apps it moved onto its devices silent until they
   open their sound again: warn in the quit dialog (and maybe offer setting
   Windows' default output to "Sonora - Game", as SteelSeries does).
4. Show apps that play on a channel's device without being added (e.g.
   Discord set to "Sonora - Chat") in that channel.
5. A virtual microphone ("Sonora - Mic") to replace VB-Cable.
6. Float/24-bit formats (16-bit only now; Windows mixes in float and
   converts).

## Testing in the VM

Never test the driver on the host. The Hyper-V VM `sonar-rs-driver-test`
(local account `testing`) has test-signing on and Secure Boot off; managing it
needs an elevated PowerShell (a UAC click on the host). It now signs
`testing` in automatically at boot: **audio only plays from the desktop
session**, so run probes there (a scheduled task with
`-LogonType Interactive`), never straight over PowerShell Direct, whose
session-0 processes play and record silence.

Reinstall: copy `x64\Debug\package\*`, the `.cer` and `devcon.exe` in; trust
the cert (Root + TrustedPublisher); `devcon remove
Root\sysvad_ComponentizedAudioSample`; `pnputil /delete-driver <oem>.inf
/uninstall`; `pnputil /add-driver ComponentizedAudioSample.inf /install`;
`devcon install ComponentizedAudioSample.inf Root\sysvad_ComponentizedAudioSample`.
The examples need `vcruntime140.dll` and `vcruntime140_1.dll` next to them.

VM setup notes: Windows 11 setup needs a virtual TPM (`Set-VMKeyProtector
-NewLocalKeyProtector`, `Enable-VMTPM`) and `BypassRAMCheck`; OOBE offline
account via `start ms-cxh:localonly`; test-signing needs Secure Boot off;
admin over PowerShell Direct needs `LocalAccountTokenFilterPolicy=1`;
`testsigning` survives restarts made from inside the guest, not `Restart-VM`.

## Build

```powershell
& "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\MSBuild\Current\Bin\amd64\MSBuild.exe" "<repo>\driver\windows-driver-samples\audio\sysvad\sysvad.sln" /p:Configuration=Debug /p:Platform=x64 /m
```

Always the 64-bit MSBuild (InfVerif has no x86 build in this WDK). The VS
installer needs `DOTNET_WpfSoftwareRendering=1` on this PC, elevation for
`--quiet`, no VS/MSBuild processes running, and `--installPath` passed inside
one pre-quoted argument string. Components: the Spectre libraries and ATL
matching the installed VC tools (14.44). Output: `x64\Debug\package\`, signed
with an auto-generated WDK test certificate.

The driver stays C++ on Microsoft's sample: there's no mature Rust binding for
PortCls/WaveRT miniports.
