// Release builds are a GUI app only: no console window alongside.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use audio_engine::{
    enumerate_sessions, list_input_devices, list_output_devices, AudioDevice, EqBand, Mixer, EQ_BANDS,
};
use common::{NoiseSuppression, Priority, Surround};
use eframe::egui;

mod appearance;
#[cfg_attr(target_os = "linux", path = "autostart_linux.rs")]
mod autostart;
#[cfg(windows)]
mod clips;
mod eq_editor;
mod eq_presets;
#[cfg(windows)]
mod file_dialogs;
#[cfg(windows)]
mod game_library;
#[cfg(windows)]
mod games;
mod guide;
#[cfg(windows)]
mod hotkey;
// Some are only for clips, which are Windows-only for now.
#[cfg_attr(not(windows), allow(dead_code))]
mod icons;
mod meter;
#[cfg(windows)]
mod moments;
mod noise;
#[cfg(windows)]
mod rename;
mod setup;
#[cfg_attr(target_os = "linux", path = "single_instance_linux.rs")]
mod single_instance;
#[cfg(windows)]
mod sounds;
mod strip;
#[cfg(windows)]
mod streams;
mod support;
mod theme;
#[cfg_attr(target_os = "linux", path = "tray_linux.rs")]
mod tray;
mod updates;

use eq_editor::EqEditor;
use meter::level_meter;
#[cfg(windows)]
use moments::Moments;
use strip::Strip;
use setup::{AddAppError, MixerPersistence};
use tray::{Tray, TrayCommand};

/// The five channels always shown as faders, matching SteelSeries Sonar's
/// own channel naming plus a dedicated Mic channel.
const FIXED_BUSES: &[&str] = &["Game", "Chat", "Aux", "Media", "Mic"];
/// Virtual surround isn't ready: its controls are hidden, and surround
/// saved by a version that showed them isn't turned on (it's saved off).
const SURROUND_SHOWN: bool = false;
const SESSION_REFRESH_INTERVAL: Duration = Duration::from_millis(1000);
const DEVICE_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
/// How often to retry restoring apps a crashed run left turned down, for
/// apps that weren't running yet the last time.
const ROUTE_RECOVERY_INTERVAL: Duration = Duration::from_secs(5);

/// Redraw rate while any meter is moving vs. while everything is silent.
/// egui still repaints immediately on input, so the idle rate only bounds
/// how quickly meters wake up when audio starts.
const ACTIVE_REPAINT_INTERVAL: Duration = Duration::from_millis(33);
const IDLE_REPAINT_INTERVAL: Duration = Duration::from_millis(250);
const METER_ACTIVITY_THRESHOLD: f32 = 0.001;
/// While hidden to the tray nothing is drawn; the app only wakes this often
/// for its background work (routing apps as they start, restoring volumes).
const HIDDEN_WAKE_INTERVAL: Duration = Duration::from_secs(1);
/// How many first frames a sign-in start keeps its window hidden for.
const START_HIDDEN_FRAMES: u32 = 5;

struct AvailableSession {
    pid: u32,
    name: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Mixer,
    Clips,
}

struct MixerApp {
    mixer: Mixer,
    /// Clips (Windows only for now).
    #[cfg(windows)]
    moments: Moments,
    tab: Tab,
    available_sessions: Vec<AvailableSession>,
    last_session_refresh: Instant,
    output_devices: Vec<AudioDevice>,
    /// Each channel's own Sonora device (with Sonora's driver), by bus: its
    /// name in Windows. Left out of `output_devices`.
    own_devices: HashMap<String, String>,
    input_devices: Vec<AudioDevice>,
    last_device_refresh: Instant,
    last_route_recovery: Instant,
    selected_bus: Option<String>,
    /// The last action that failed, shown in the channel panel.
    status: Option<String>,
    persistence: MixerPersistence,
    /// Problems loading settings, shown until dismissed.
    config_notices: Vec<String>,
    /// `None` if the tray icon couldn't be added; closing the window then
    /// quits, since there'd be no way to bring it back.
    tray: Option<Tray>,
    /// Set by the tray's Quit, so closing the window really exits.
    quitting: Arc<AtomicBool>,
    /// Whether this run already said it keeps running in the tray.
    tray_hint_shown: bool,
    eq_presets: EqPresetState,
    eq_editor: EqEditor,
    add_by_name: AddByName,
    /// Started at sign-in: frames left during which to keep the window
    /// hidden, since eframe shows it once after its first frame whatever it
    /// was created with.
    start_hidden_frames: u32,
    colors_window: appearance::ColorsWindow,
    #[cfg(windows)]
    streams_window: streams::StreamsWindow,
    about_window: support::AboutWindow,
    updater: updates::Updater,
    guide: guide::Guide,
}

impl MixerApp {
    // eframe/winit has already initialized COM (apartment-threaded) on this
    // thread by the time this runs; enumerate_sessions's plain CoCreateInstance
    // calls work fine under that apartment, so this thread doesn't need its
    // own ComGuard. Only the mixer's dedicated capture/render threads need
    // (and independently set up) their own COM apartment.
    fn new(ctx: &egui::Context, start_hidden: bool) -> audio_engine::Result<Self> {
        let mixer = Mixer::start()?;
        for bus in FIXED_BUSES {
            mixer.ensure_bus(bus);
        }
        // The Mic channel sends your processed voice to other apps through
        // a virtual cable; until you pick one it goes nowhere, since
        // hearing your own mic throws you off while talking (the saved
        // setting, if any, wins).
        mixer.set_bus_send("Mic", true);
        mixer.set_bus_heard("Mic", false);
        // Late sound is noticeable in games and voice; music and video can
        // take more delay for fewer dropouts.
        for bus in ["Game", "Chat", "Mic"] {
            mixer.set_bus_priority(bus, Priority::High);
        }
        let persistence = MixerPersistence::restore(&mixer);
        #[cfg(windows)]
        let moments = Moments::new(ctx, &mixer);
        let quitting = Arc::new(AtomicBool::new(false));
        let tray = {
            let ctx = ctx.clone();
            let quitting = quitting.clone();
            Tray::start(move |command| {
                match command {
                    TrayCommand::Open => tray::show_main_window(&ctx),
                    TrayCommand::Quit => {
                        if tray::confirm_quit() {
                            quitting.store(true, Ordering::Relaxed);
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    }
                }
                ctx.request_repaint();
            })
            .ok()
        };
        Ok(Self {
            mixer,
            #[cfg(windows)]
            moments,
            tab: Tab::Mixer,
            available_sessions: Vec::new(),
            last_session_refresh: Instant::now() - SESSION_REFRESH_INTERVAL,
            output_devices: Vec::new(),
            own_devices: HashMap::new(),
            input_devices: Vec::new(),
            last_device_refresh: Instant::now() - DEVICE_REFRESH_INTERVAL,
            last_route_recovery: Instant::now(),
            selected_bus: None,
            status: None,
            persistence,
            config_notices: common::take_config_notices(),
            tray,
            quitting,
            tray_hint_shown: false,
            eq_presets: EqPresetState::load(),
            eq_editor: EqEditor::default(),
            add_by_name: AddByName::default(),
            start_hidden_frames: if start_hidden { START_HIDDEN_FRAMES } else { 0 },
            colors_window: appearance::ColorsWindow::default(),
            #[cfg(windows)]
            streams_window: streams::StreamsWindow::default(),
            about_window: support::AboutWindow::default(),
            updater: updates::Updater::start(ctx),
            guide: {
                // The tour shows once, the first time Sonora opens.
                let mut guide = guide::Guide::default();
                if !common::load_presets().guide.seen {
                    guide.start();
                }
                guide
            },
        })
    }

    fn refresh_sessions(&mut self) {
        if self.last_session_refresh.elapsed() < SESSION_REFRESH_INTERVAL {
            return;
        }
        self.last_session_refresh = Instant::now();

        let Ok(sessions) = enumerate_sessions() else {
            return;
        };
        let own_pid = std::process::id();
        let mut sessions: Vec<AvailableSession> = sessions
            .into_iter()
            .filter(|s| s.process_id != 0 && s.process_id != own_pid && !s.display_name.is_empty())
            .map(|s| AvailableSession {
                pid: s.process_id,
                name: s.display_name,
            })
            .collect();
        sessions.sort_by_key(|s| s.pid);
        sessions.dedup_by_key(|s| s.pid);
        self.available_sessions = sessions;
    }

    /// The save-a-clip hotkey, for the guide ("" where there are no clips).
    fn clip_hotkey(&self) -> String {
        #[cfg(windows)]
        return self.moments.hotkey_label();
        #[cfg(not(windows))]
        String::new()
    }

    fn channel_color(&self, bus: &str) -> egui::Color32 {
        let index = FIXED_BUSES.iter().position(|b| *b == bus).unwrap_or(0);
        theme::channel_color(index)
    }

    /// Everything in a channel's settings panel, in sections.
    #[allow(clippy::too_many_arguments)]
    fn channel_settings(
        &mut self,
        ui: &mut egui::Ui,
        selected: &str,
        bus: &audio_engine::BusInfo,
        sources: &[audio_engine::SourceInfo],
        mic_already_added: bool,
        active_pids: &HashSet<u32>,
        color: egui::Color32,
    ) {
        if selected == "Mic" {
            theme::section(ui, "Microphone");
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                // The Mic channel's device is the microphone it records.
                let mic = sources.iter().find(|s| s.pid.is_none());
                ui.horizontal(|ui| {
                    ui.label("Microphone");
                    let current = mic.and_then(|m| m.input_device.as_deref());
                    let none_label = if mic.is_some() { "System default" } else { "Not added" };
                    if let Some(picked) = device_choice(ui, "input-device", &self.input_devices, current, none_label) {
                        let result = match mic {
                            Some(mic) => self.mixer.set_mic_device(mic.id, picked),
                            None => self.mixer.add_mic_source("Microphone", "Mic", picked),
                        };
                        self.status = result.err().map(|e| format!("Couldn't open that microphone: {}", e.message()));
                    }
                });
                if !mic_already_added && ui.add(theme::primary_button("Add my microphone")).clicked() {
                    let result = self.mixer.add_mic_source("Microphone", "Mic", None);
                    self.status = result.err().map(|e| format!("Couldn't open the microphone: {}", e.message()));
                }
                self.voice_send_ui(ui, selected, bus);
                let mut monitor = bus.monitor;
                if ui
                    .checkbox(&mut monitor, "Listen to my mic")
                    .on_hover_text(
                        "Plays your voice back to you, with its EQ and noise removal, to check how you sound. \
                         Only you hear this copy. Turn it off when you're done.",
                    )
                    .changed()
                {
                    self.mixer.set_bus_monitor(selected, monitor);
                }
            });
            theme::section(ui, "Noise removal");
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                noise::noise_controls(ui, self.mixer.mic_cleanup(), mic_already_added);
            });
        } else {
            theme::section(ui, "Output");
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label("Plays on");
                    let current = bus.device_id.as_deref();
                    if let Some(picked) = device_choice(ui, "output-device", &self.output_devices, current, "System default") {
                        self.mixer.set_bus_device(selected, picked);
                    }
                });
                if bus.device_id.is_some() {
                    ui.horizontal(|ui| {
                        ui.label("If it disconnects");
                        let mut fallback = bus.fallback_to_default;
                        egui::ComboBox::from_id_salt("disconnect-choice")
                            .selected_text(if fallback { "Play on default output" } else { "Go silent" })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut fallback, true, "Play on default output");
                                ui.selectable_value(&mut fallback, false, "Go silent");
                            });
                        if fallback != bus.fallback_to_default {
                            self.mixer.set_bus_fallback(selected, fallback);
                        }
                    });
                }
                self.priority_row(ui, selected, bus);
                route_note(ui, bus, self.own_devices.contains_key(selected));
                if let Some(own) = self.own_devices.get(selected) {
                    ui.label(
                        egui::RichText::new(format!(
                            "Any app set to play on \"{own}\" (in its own settings, or Windows' volume mixer) is \
                             heard through this channel."
                        ))
                        .small()
                        .color(theme::text_muted()),
                    );
                }
            });
        }
        if selected == "Mic" {
            theme::section(ui, "Delay");
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.priority_row(ui, selected, bus);
            });
        }

        theme::section(ui, "EQ");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            if selected != "Mic" && !audio_engine::per_app_capture_supported() {
                ui.label(
                    egui::RichText::new("On your Windows the EQ can't reach apps: it needs Windows 11.")
                        .small()
                        .color(theme::warning()),
                );
            }
            eq_switch(ui, &self.mixer, selected, bus.eq_enabled, Some(&mut self.eq_editor.big));
            eq_preset_controls(ui, &self.mixer, selected, bus.eq, &mut self.eq_presets);
            self.eq_editor.ui(ui, &self.mixer, bus, 170.0, false);
        });

        if selected == "Mic" {
            return;
        }
        if SURROUND_SHOWN {
            theme::section(ui, "Surround");
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                surround_controls(ui, &self.mixer, selected, bus.surround);
            });
        }

        theme::section(ui, "Apps in this channel");
        let mine: Vec<&audio_engine::SourceInfo> = sources.iter().filter(|s| s.bus == selected && s.pid.is_some()).collect();
        // A saved app with one copy already here (a second Discord, say)
        // isn't listed again as waiting.
        let here: Vec<&str> = mine.iter().filter_map(|s| s.program.as_deref()).collect();
        let waiting: Vec<String> = self
            .persistence
            .waiting_apps(selected)
            .filter(|app| !here.contains(app))
            .map(str::to_string)
            .collect();
        if mine.is_empty() && waiting.is_empty() {
            ui.label(egui::RichText::new("None yet. Add one below.").color(theme::text_muted()));
        }
        for source in mine {
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(app_label(&source.name)).strong())
                        .on_hover_text(format!("{} (process {})", source.name, source.pid.unwrap_or_default()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(egui::Button::new("Remove").small()).clicked() {
                            self.mixer.remove_source(source.id);
                        }
                        level_meter(ui, ("source", source.id), source.level, color);
                    });
                });
                ui.horizontal(|ui| {
                    let mut muted = source.muted;
                    if ui.checkbox(&mut muted, "Mute").changed() {
                        self.mixer.set_source_muted(source.id, muted);
                    }
                    let mut gain = source.gain;
                    if ui
                        .add(egui::Slider::new(&mut gain, 0.0..=2.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)))
                        .changed()
                    {
                        self.mixer.set_source_gain(source.id, gain);
                    }
                });
                // Why an app in a channel that plays direct doesn't yet.
                if bus.direct && !source.direct {
                    let boosted = source.gain * bus.gain * self.mixer.master_gain() > 1.0 + 1e-3;
                    let why = if boosted {
                        "Above 100%, it plays through Sonora, which adds delay."
                    } else {
                        "Plays through Sonora until it opens its sound again. Restart it for no added delay."
                    };
                    ui.label(egui::RichText::new(why).small().color(theme::text_muted()));
                } else if !bus.direct && source.direct {
                    // Waiting to move to the channel's own device, or to the
                    // silent output (Discord streams).
                    let why = match self.own_devices.get(&source.bus) {
                        Some(own) => format!(
                            "Plays without this channel's EQ until it opens its sound again and moves to \"{own}\". \
                             Restart it to hear the EQ."
                        ),
                        None => "Plays without this channel's EQ until it opens its sound again, so streams of it \
                                 keep their sound. Restart it to hear the EQ."
                            .to_string(),
                    };
                    ui.label(egui::RichText::new(why).small().color(theme::text_muted()));
                }
            });
        }
        for app in waiting {
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(capitalized(app_label(&app))).strong());
                    ui.label(egui::RichText::new("joins when it starts").small().color(theme::text_muted()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(egui::Button::new("Remove").small()).clicked() {
                            self.persistence.forget_waiting_app(selected, &app);
                        }
                    });
                });
            });
        }

        theme::section(ui, "Add an app");
        let addable: Vec<&AvailableSession> =
            self.available_sessions.iter().filter(|s| !active_pids.contains(&s.pid)).collect();
        if addable.is_empty() {
            ui.label(egui::RichText::new("No other apps are playing sound right now.").color(theme::text_muted()));
        }
        let mut add = None;
        for session in addable {
            ui.horizontal(|ui| {
                ui.label(app_label(&session.name)).on_hover_text(format!("{} (process {})", session.name, session.pid));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(egui::Button::new("Add").small()).clicked() {
                        add = Some((session.pid, session.name.clone()));
                    }
                });
            });
        }
        if let Some((pid, name)) = add {
            if let Err(error) = self.mixer.add_source(pid, name, selected.to_string()) {
                self.status = Some(format!("Couldn't add that app: {}", error.message()));
            }
        }
        self.add_by_name_ui(ui, selected, sources);
    }

    /// Under the app list: adds a program that isn't listed (it hasn't
    /// played anything yet, say) by its name, or picked from disk. It's
    /// saved like an app added from the list, so it joins `bus` whenever
    /// it plays, and is removed the same way.
    fn add_by_name_ui(&mut self, ui: &mut egui::Ui, bus: &str, sources: &[audio_engine::SourceInfo]) {
        let Some(mut typed) = self.add_by_name.typed.take_if(|_| self.add_by_name.bus == bus) else {
            if ui.link("Can't find your program? Add it manually").clicked() {
                self.add_by_name = AddByName { bus: bus.to_string(), typed: Some(String::new()), focus: true, error: None };
            }
            return;
        };
        ui.label(
            egui::RichText::new("Type the program's name or pick it. It joins this channel whenever it plays.")
                .small()
                .color(theme::text_muted()),
        );
        let (mut add, mut done) = (false, false);
        ui.horizontal(|ui| {
            let field = ui.add(egui::TextEdit::singleline(&mut typed).hint_text(PROGRAM_NAME_HINT).desired_width(140.0));
            if std::mem::take(&mut self.add_by_name.focus) {
                field.request_focus();
            }
            add = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            #[cfg(windows)]
            if ui.button("Browse…").clicked() {
                if let Some(path) = file_dialogs::pick_program() {
                    typed = path.display().to_string();
                    add = true;
                }
            }
            add |= ui.add_enabled(!typed.trim().is_empty(), theme::primary_button("Add")).clicked();
            done = ui.button("Cancel").clicked();
        });
        if add && !typed.trim().is_empty() {
            match self.persistence.add_app_by_name(bus, &typed, sources) {
                Ok(_) => done = true,
                Err(error) => {
                    let app = setup::app_key(&typed).map(|app| capitalized(app_label(&app))).unwrap_or_default();
                    self.add_by_name.error = Some(match error {
                        AddAppError::NotAProgram => format!("That isn't a program's name. Try one like {PROGRAM_NAME_HINT}."),
                        AddAppError::AlreadyIn(channel) if channel == bus => format!("{app} is already in this channel."),
                        AddAppError::AlreadyIn(channel) => format!("{app} is already in {channel}. Remove it there to add it here."),
                    });
                }
            }
        }
        if done {
            self.add_by_name = AddByName::default();
            return;
        }
        self.add_by_name.typed = Some(typed);
        if let Some(error) = &self.add_by_name.error {
            ui.colored_label(theme::danger(), error);
        }
    }

    fn priority_row(&mut self, ui: &mut egui::Ui, selected: &str, bus: &audio_engine::BusInfo) {
        ui.horizontal(|ui| {
            ui.label("Priority");
            let mut priority = bus.priority;
            let label = |p: Priority| match p {
                Priority::High => "High (least delay)",
                Priority::Normal => "Normal",
                Priority::Low => "Low (smoothest)",
            };
            egui::ComboBox::from_id_salt("priority-choice")
                .selected_text(label(priority))
                .show_ui(ui, |ui| {
                    for p in [Priority::High, Priority::Normal, Priority::Low] {
                        ui.selectable_value(&mut priority, p, label(p));
                    }
                })
                .response
                .on_hover_text(
                    "How much delay this channel may have. High keeps it as small as it can (for games \
                     and voice); Low leaves room so it never crackles when your PC is busy (for music \
                     and video). If a High channel crackles, try Normal.",
                );
            if priority != bus.priority {
                self.mixer.set_bus_priority(selected, priority);
            }
            ui.label(egui::RichText::new(format!("~{:.0} ms", bus.delay_ms)).color(theme::text_muted())).on_hover_text(
                "Sonora's own delay for this channel. For apps, Windows adds about 45 ms more \
                 before Sonora gets their sound (measured on this PC).",
            );
        });
    }

}

/// Under an app channel's priority: whether its apps play straight on its
/// device (no added delay) or through Sonora, and why. `own_device`: the
/// channel has its own Sonora device, which brings it the EQ even where
/// Windows can't record single apps.
fn route_note(ui: &mut egui::Ui, bus: &audio_engine::BusInfo, own_device: bool) {
    let eq_on = bus.eq_enabled && bus.eq.iter().any(EqBand::shapes);
    let surround_on = SURROUND_SHOWN && bus.surround.enabled;
    let processing =
        if SURROUND_SHOWN { "The EQ, surround and turning an app above 100%" } else { "The EQ and turning an app above 100%" };
    let (text, color) = if !audio_engine::per_app_capture_supported() && !own_device {
        (
            format!(
                "Your Windows can't record single apps (that needs Windows 11), so apps here play straight on the \
                 device at this channel's volume, with no added delay. {processing} can't reach them, and an app \
                 that's already playing moves once it opens its sound again (restart it)."
            ),
            theme::warning(),
        )
    } else if bus.direct {
        ("Apps here play straight on the device: no added delay.".to_string(), theme::accent())
    } else if eq_on || surround_on {
        let why = match (eq_on, surround_on) {
            (true, true) => "The EQ and surround are on",
            (true, false) => "The EQ is on",
            (false, _) => "Surround is on",
        };
        let fix = if SURROUND_SHOWN { "With a flat EQ and surround off" } else { "With a flat EQ" };
        (
            format!("{why}, so apps here play through Sonora, about 60 ms later. {fix} they play straight on the device, with no added delay."),
            theme::text_muted(),
        )
    } else {
        return;
    };
    ui.label(egui::RichText::new(text).small().color(color));
}

impl MixerApp {
    /// Where the Mic channel sends your processed voice: a virtual cable
    /// that Discord and games then use as a microphone, or nowhere.
    fn voice_send_ui(&mut self, ui: &mut egui::Ui, bus_name: &str, bus: &audio_engine::BusInfo) {
        let cable = self.output_devices.iter().find(|d| d.voice_cable_mic.is_some()).cloned();
        let sending_to = bus.heard.then(|| bus.device_id.clone());
        let label = match &sending_to {
            None => "Nowhere".to_string(),
            Some(None) => "Default output (you'll hear yourself)".to_string(),
            Some(Some(id)) => self
                .output_devices
                .iter()
                .find(|d| &d.id == id)
                .map_or("(disconnected device)".to_string(), |d| d.name.clone()),
        };
        let mut picked: Option<Option<String>> = None;
        ui.horizontal(|ui| {
            ui.strong("Send my voice to");
            egui::ComboBox::from_id_salt("voice-send").selected_text(label).width(260.0).show_ui(ui, |ui| {
                if ui.selectable_label(sending_to.is_none(), "Nowhere").clicked() {
                    picked = Some(None);
                }
                // The cable first: it's what this is for.
                let mut devices: Vec<&AudioDevice> = self.output_devices.iter().collect();
                devices.sort_by_key(|d| d.voice_cable_mic.is_none());
                for device in devices {
                    let selected = sending_to.as_ref().and_then(|s| s.as_deref()) == Some(device.id.as_str());
                    if ui.selectable_label(selected, &device.name).clicked() {
                        picked = Some(Some(device.id.clone()));
                    }
                }
            });
        });
        if let Some(choice) = picked {
            self.mixer.set_bus_heard(bus_name, choice.is_some());
            self.mixer.set_bus_device(bus_name, choice);
        }
        let to_cable = matches!(&sending_to, Some(Some(id)) if cable.as_ref().is_some_and(|c| &c.id == id));
        match (&cable, to_cable) {
            (Some(cable), true) => {
                let mic = cable.voice_cable_mic.as_deref().unwrap_or_default();
                ui.weak(format!("In Discord and games, pick \"{mic}\" as your microphone."));
                // Two noise removers in a row make a voice sound underwater.
                if self.mixer.mic_cleanup().mode() != NoiseSuppression::Off {
                    ui.weak("Turn off their own noise suppression (Krisp in Discord): Sonora already cleans your voice.");
                }
            }
            (Some(cable), false) => {
                ui.horizontal(|ui| {
                    ui.weak("Virtual cable found.");
                    if ui.button("Send my voice to it").clicked() {
                        self.mixer.set_bus_heard(bus_name, true);
                        self.mixer.set_bus_device(bus_name, Some(cable.id.clone()));
                    }
                });
            }
            #[cfg(windows)]
            (None, _) => {
                ui.horizontal_wrapped(|ui| {
                    ui.weak(
                        "To use your cleaned-up voice in Discord and games, install the free VB-Audio Virtual \
                         Cable, then pick it here.",
                    );
                    if ui.small_button("Get it").clicked() {
                        support::open_url("https://vb-audio.com/Cable/");
                    }
                });
            }
            // Sonora sets up its own virtual microphone on Linux.
            #[cfg(not(windows))]
            (None, _) => {
                ui.weak("Sonora couldn't set up its virtual microphone. Restarting Sonora may help.");
            }
        }
    }

    fn refresh_devices(&mut self) {
        if self.last_device_refresh.elapsed() < DEVICE_REFRESH_INTERVAL {
            return;
        }
        self.last_device_refresh = Instant::now();
        if let Ok(mut devices) = list_output_devices() {
            // Sonora's own devices are where apps play to be heard through a
            // channel, never where a channel (or your voice) plays.
            let own = self.mixer.channel_devices();
            self.own_devices = own
                .iter()
                .filter_map(|(bus, id)| Some((bus.clone(), devices.iter().find(|device| &device.id == id)?.name.clone())))
                .collect();
            devices.retain(|device| !own.values().any(|id| *id == device.id));
            self.output_devices = devices;
        }
        if let Ok(devices) = list_input_devices() {
            self.input_devices = devices;
        }
    }
}

/// What a program's name looks like, for "Add it manually".
#[cfg(windows)]
const PROGRAM_NAME_HINT: &str = "deadlock.exe";
#[cfg(not(windows))]
const PROGRAM_NAME_HINT: &str = "firefox";

/// A program's name being typed in to add it manually, and why the last
/// one wasn't added.
#[derive(Default)]
struct AddByName {
    /// The channel it's being added to.
    bus: String,
    typed: Option<String>,
    /// Focus the name field on the frame it appears.
    focus: bool,
    error: Option<String>,
}

/// Your saved EQ presets, and the name being typed to save one.
#[derive(Default)]
struct EqPresetState {
    saved: Vec<common::NamedEq>,
    naming: Option<String>,
    /// Focus the name field on the frame it appears.
    focus_name: bool,
    error: Option<String>,
}

impl EqPresetState {
    fn load() -> Self {
        Self { saved: common::load_presets().eq_presets, ..Self::default() }
    }

    fn store(&mut self) {
        let saved = self.saved.clone();
        self.error = common::update_presets(|presets| presets.eq_presets = saved)
            .err()
            .map(|e| format!("Couldn't save presets: {e}"));
    }
}

/// The preset menu with saving and deleting your own presets.
fn eq_preset_controls(
    ui: &mut egui::Ui,
    mixer: &Mixer,
    bus_name: &str,
    bands: [EqBand; EQ_BANDS],
    presets: &mut EqPresetState,
) {
    let current = eq_presets::matching(&bands, &presets.saved).map(str::to_string);
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.label("Preset");
        egui::ComboBox::from_id_salt("eq-preset")
            .selected_text(current.as_deref().unwrap_or("Custom"))
            .height(480.0)
            .show_ui(ui, |ui| {
                let mut item = |ui: &mut egui::Ui, name: &str, bands: [EqBand; EQ_BANDS]| {
                    if ui.selectable_label(current.as_deref() == Some(name), name).clicked() {
                        picked = Some(bands);
                    }
                };
                item(ui, eq_presets::FLAT.name, eq_presets::FLAT.bands());
                for category in eq_presets::categories_for(bus_name) {
                    ui.separator();
                    ui.weak(category.name);
                    for preset in category.presets {
                        item(ui, preset.name, preset.bands());
                    }
                }
                if !presets.saved.is_empty() {
                    ui.separator();
                    ui.weak("Yours");
                    for preset in &presets.saved {
                        item(ui, &preset.name, preset.bands);
                    }
                }
            });
        if presets.naming.is_none() && ui.button("Save as...").clicked() {
            presets.naming = Some(String::new());
            presets.focus_name = true;
        }
        let yours = current.as_ref().and_then(|name| presets.saved.iter().position(|p| &p.name == name));
        if let Some(index) = yours {
            if ui.button("Delete").clicked() {
                presets.saved.remove(index);
                presets.store();
            }
        }
    });
    if let Some(picked) = picked {
        for (index, band) in picked.into_iter().enumerate() {
            mixer.set_bus_eq_band(bus_name, index, band);
        }
        mixer.set_bus_eq_enabled(bus_name, true);
    }
    if let Some(mut typed) = presets.naming.take() {
        let mut done = false;
        ui.horizontal(|ui| {
            let field = ui.add(egui::TextEdit::singleline(&mut typed).hint_text("Preset name").desired_width(160.0));
            if std::mem::take(&mut presets.focus_name) {
                field.request_focus();
            }
            let name = typed.trim().to_string();
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.add_enabled(!name.is_empty(), egui::Button::new("Save")).clicked() || entered) && !name.is_empty() {
                // Saving under an existing name replaces that preset.
                presets.saved.retain(|p| p.name != name);
                presets.saved.push(common::NamedEq { name, bands });
                presets.store();
                done = true;
            }
            if ui.button("Cancel").clicked() {
                done = true;
            }
        });
        if !done {
            presets.naming = Some(typed);
        }
    }
    if let Some(error) = &presets.error {
        ui.colored_label(theme::danger(), error);
    }
}

/// The EQ's on/off switch and, given `big`, the button for the big window.
fn eq_switch(ui: &mut egui::Ui, mixer: &Mixer, bus_name: &str, enabled: bool, big: Option<&mut bool>) {
    ui.horizontal(|ui| {
        let mut on = enabled;
        if ui.checkbox(&mut on, "EQ on").on_hover_text("Off, the EQ changes nothing but keeps its bands").changed() {
            mixer.set_bus_eq_enabled(bus_name, on);
        }
        if let Some(big) = big {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Bigger").on_hover_text("The EQ in a big window").clicked() {
                    *big = true;
                }
            });
        }
    });
}

/// Virtual surround: on or off, and how far away its speakers are.
fn surround_controls(ui: &mut egui::Ui, mixer: &Mixer, bus_name: &str, surround: Surround) {
    let mut changed = surround;
    ui.checkbox(&mut changed.enabled, "Virtual surround for headphones").on_hover_text(
        "Plays this channel as if from speakers in a room around you, rather than inside your head. \
         Turn off any other surround (Windows Sonic, your headset's own software) so it isn't done twice. \
         Clips keep the normal sound.",
    );
    ui.add_enabled_ui(changed.enabled, |ui| {
        ui.horizontal(|ui| {
            ui.label("Speaker distance");
            ui.add(
                egui::Slider::new(&mut changed.distance_m, Surround::MIN_DISTANCE_M..=Surround::MAX_DISTANCE_M)
                    .step_by(0.1)
                    .fixed_decimals(1)
                    .suffix(" m"),
            )
            .on_hover_text("Closer sounds drier and more direct; farther brings in more of the room.");
        });
    });
    ui.weak("Apps send Sonora stereo, so their sound comes from two speakers in front of you.");
    if changed != surround {
        mixer.set_bus_surround(bus_name, changed);
    }
}

/// `name` with its first letter in capitals ("discord" -> "Discord"), for
/// names that come from lowercase executable names.
fn capitalized(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// An app's name for showing: its executable name without ".exe".
fn app_label(name: &str) -> &str {
    let len = name.len();
    if len > 4 && name[len - 4..].eq_ignore_ascii_case(".exe") {
        &name[..len - 4]
    } else {
        name
    }
}

/// A device menu (playback devices for a bus, or microphones and line-ins
/// for the Mic channel) showing `current` (`None`: `none_label`). Returns the
/// device just picked, `Some(None)` being the system default.
fn device_choice(
    ui: &mut egui::Ui,
    id_salt: &str,
    devices: &[AudioDevice],
    current: Option<&str>,
    none_label: &str,
) -> Option<Option<String>> {
    let current_name = match current {
        Some(id) => devices.iter().find(|d| d.id == id).map_or("(disconnected device)", |d| d.name.as_str()),
        None => none_label,
    };
    let mut picked = None;
    egui::ComboBox::from_id_salt(id_salt).selected_text(current_name).show_ui(ui, |ui| {
        if ui.selectable_label(current.is_none(), "System Default").clicked() {
            picked = Some(None);
        }
        for device in devices {
            if ui.selectable_label(current == Some(device.id.as_str()), &device.name).clicked() {
                picked = Some(Some(device.id.clone()));
            }
        }
    });
    picked
}

impl eframe::App for MixerApp {
    /// What keeps going whether or not the window is shown: eframe calls
    /// this before every frame, and on its own while the window is hidden
    /// (when it skips [`Self::ui`]).
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.refresh_sessions();
        self.refresh_devices();
        if self.last_route_recovery.elapsed() >= ROUTE_RECOVERY_INTERVAL {
            self.last_route_recovery = Instant::now();
            self.mixer.recover_routed_volumes();
        }
        self.persistence.tick(&self.mixer, &self.available_sessions);
        #[cfg(windows)]
        self.moments.tick();
        self.colors_window.tick(ctx);
        if tray::main_window_shown() == Some(false) {
            ctx.request_repaint_after(HIDDEN_WAKE_INTERVAL);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Update now: the new version has started (it waits for this one).
        if self.updater.take_restart() {
            self.quitting.store(true, Ordering::Relaxed);
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // Closing the window hides it to the tray: routing and clip
        // recording keep running. The tray's Quit exits.
        if ui.ctx().input(|i| i.viewport().close_requested()) && !self.quitting.load(Ordering::Relaxed) {
            if let Some(tray) = &self.tray {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
                tray::hide_main_window(ui.ctx());
                if !self.tray_hint_shown {
                    tray.notify(
                        "Sonora is still running",
                        "It keeps routing audio and recording clips. Right-click its tray icon to quit.",
                    );
                    self.tray_hint_shown = true;
                }
            }
        }
        // Levels are peaks since the previous read: read each once a frame.
        let buses = self.mixer.buses();
        let sources = self.mixer.sources();
        let master_level = self.mixer.master_level();

        if self.start_hidden_frames > 0 && self.tray.is_some() {
            tray::hide_main_window(ui.ctx());
            self.start_hidden_frames -= 1;
            ui.ctx().request_repaint();
            return;
        }
        if tray::main_window_shown() == Some(false) {
            ui.ctx().request_repaint_after(HIDDEN_WAKE_INTERVAL);
            return;
        }

        let meters_active = master_level > METER_ACTIVITY_THRESHOLD
            || buses.iter().any(|b| b.level > METER_ACTIVITY_THRESHOLD)
            || sources.iter().any(|s| s.level > METER_ACTIVITY_THRESHOLD);
        ui.ctx().request_repaint_after(if meters_active {
            ACTIVE_REPAINT_INTERVAL
        } else {
            IDLE_REPAINT_INTERVAL
        });

        // The guide moves the app to what each step is about.
        match self.guide.view() {
            Some(guide::View::Mixer(panel)) => {
                self.tab = Tab::Mixer;
                self.selected_bus = panel.map(str::to_string);
            }
            Some(guide::View::Clips) => self.tab = Tab::Clips,
            None => {}
        }
        self.colors_window.show(ui.ctx());
        #[cfg(windows)]
        self.streams_window.show(ui.ctx(), &self.mixer, &self.output_devices, &self.mixer.buses(), !self.own_devices.is_empty());
        self.about_window.show(ui.ctx(), &self.mixer);
        self.updater.show(ui.ctx());
        if let Some(guide::Outcome::Done) = self.guide.show(ui.ctx(), &self.clip_hotkey()) {
            self.tab = Tab::Mixer;
            self.selected_bus = None;
            if let Err(error) = common::update_presets(|presets| presets.guide.seen = true) {
                self.config_notices.push(format!("Couldn't save that you've seen the guide: {error}"));
            }
        }

        egui::Panel::top("header")
            .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(18, 10)))
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Sonora").size(21.0).strong().color(theme::text()));
                    let version = egui::Label::new(
                        egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION"))).small().color(theme::text_muted()),
                    );
                    if ui.add(version.sense(egui::Sense::click())).on_hover_text("Updates").clicked() {
                        self.updater.open();
                    }
                    self.updater.badge(ui);
                    ui.add_space(18.0);
                    // Clips are Windows-only for now.
                    let tabs: &[(Tab, &str)] =
                        if cfg!(windows) { &[(Tab::Mixer, "Mixer"), (Tab::Clips, "Clips")] } else { &[(Tab::Mixer, "Mixer")] };
                    for &(tab, label) in tabs {
                        let selected = self.tab == tab;
                        let text = egui::RichText::new(label).size(14.5);
                        let button = if selected {
                            theme::primary_button(label).min_size(egui::vec2(76.0, 30.0))
                        } else {
                            egui::Button::new(text.color(theme::text_muted())).frame(false).min_size(egui::vec2(76.0, 30.0))
                        };
                        let response = ui.add(button);
                        if response.clicked() {
                            self.tab = tab;
                        }
                        if tab == Tab::Clips {
                            guide::target(ui.ctx(), "clips-tab", response.rect);
                        }
                    }
                    ui.add_space(6.0);
                    let menu = ui.menu_button(egui::RichText::new("Menu").size(14.5).color(theme::text_muted()), |ui| {
                        if ui.button("Colors…").clicked() {
                            self.colors_window.open();
                            ui.close();
                        }
                        #[cfg(windows)]
                        if ui.button("Discord streams…").clicked() {
                            self.streams_window.open();
                            ui.close();
                        }
                        if ui.button("Getting started guide").clicked() {
                            self.guide.start();
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Updates…").clicked() {
                            self.updater.open();
                            ui.close();
                        }
                        if ui.button("About and bug reports…").clicked() {
                            self.about_window.open();
                            ui.close();
                        }
                    });
                    guide::target(ui.ctx(), "menu", menu.response.rect);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        level_meter(ui, "master", master_level, theme::accent());
                        let mut gain = self.mixer.master_gain();
                        ui.label(egui::RichText::new(format!("{:.0}%", gain * 100.0)).color(theme::text_muted()));
                        if ui
                            .add(egui::Slider::new(&mut gain, 0.0..=2.0).show_value(false))
                            .on_hover_text("Everything you hear. Doesn't change your voice sent to Discord and games.")
                            .changed()
                        {
                            self.mixer.set_master_gain(gain);
                        }
                        ui.label(egui::RichText::new("Master").strong());
                        guide::target(ui.ctx(), "master", ui.min_rect());
                    });
                });
                if !self.config_notices.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(theme::warning(), self.config_notices.join(" "));
                        if ui.small_button("Dismiss").clicked() {
                            self.config_notices.clear();
                        }
                    });
                }
            });
        #[cfg(windows)]
        if self.tab == Tab::Clips {
            self.moments.tab(ui, &self.mixer);
            return;
        }

        let mic_already_added = sources.iter().any(|s| s.pid.is_none());
        let active_pids: HashSet<u32> = sources.iter().filter_map(|s| s.pid).collect();

        // --- Settings for the selected channel (device, EQ, apps) ---
        if let Some(selected) = self.selected_bus.clone() {
            let color = self.channel_color(&selected);
            let panel = egui::Panel::right("bus_detail")
                .min_size(400.0)
                .default_size(430.0)
                .frame(
                    egui::Frame::new()
                        .fill(theme::surface())
                        .inner_margin(egui::Margin::same(16))
                        .stroke(egui::Stroke::new(1.0, theme::border())),
                )
                .show(ui, |ui| {
                    let Some(bus) = buses.iter().find(|b| b.name == selected) else {
                        return;
                    };
                    ui.horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                        ui.painter().circle_filled(dot.center(), 6.0, color);
                        ui.heading(&selected);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if icons::close_button(ui, "Close").on_hover_text("Close").clicked() {
                                self.selected_bus = None;
                            }
                        });
                    });
                    if let Some(status) = &self.status {
                        ui.colored_label(theme::danger(), status);
                    }
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        self.channel_settings(ui, &selected, bus, &sources, mic_already_added, &active_pids, color);
                    });
                });
            guide::target(ui.ctx(), "channel-panel", panel.response.rect);
            if self.eq_editor.big {
                if let Some(bus) = buses.iter().find(|b| b.name == selected) {
                    let mut open = true;
                    egui::Window::new(format!("{selected} EQ"))
                        .open(&mut open)
                        .default_size([920.0, 460.0])
                        .resizable(true)
                        .show(ui.ctx(), |ui| {
                            eq_switch(ui, &self.mixer, &selected, bus.eq_enabled, None);
                            eq_preset_controls(ui, &self.mixer, &selected, bus.eq, &mut self.eq_presets);
                            let height = (ui.available_height() - 40.0).max(260.0);
                            self.eq_editor.ui(ui, &self.mixer, bus, height, true);
                        });
                    self.eq_editor.big = open;
                }
            }
            if self.selected_bus.is_none() {
                ui.ctx().request_repaint();
            }
        }

        // --- Channel strips ---
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::same(20)))
            .show(ui, |ui| {
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    let strips = ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        for &bus_name in FIXED_BUSES {
                            let bus = buses.iter().find(|b| b.name == bus_name);
                            let app_count = sources.iter().filter(|s| s.bus == bus_name && s.pid.is_some()).count();
                            let detail = match bus_name {
                                "Mic" if !mic_already_added => "No mic added".to_string(),
                                "Mic" if bus.is_some_and(|b| b.heard) => "Voice sent".to_string(),
                                "Mic" => "Voice not sent".to_string(),
                                _ => match app_count {
                                    0 => "No apps".to_string(),
                                    1 => "1 app".to_string(),
                                    n => format!("{n} apps"),
                                },
                            };
                            let response = Strip {
                                name: bus_name,
                                color: self.channel_color(bus_name),
                                gain: bus.map_or(1.0, |b| b.gain),
                                muted: bus.is_some_and(|b| b.muted),
                                peak: bus.map_or(0.0, |b| b.level),
                                detail,
                                selected: self.selected_bus.as_deref() == Some(bus_name),
                            }
                            .show(ui);
                            if response.selected {
                                self.selected_bus = Some(bus_name.to_string());
                            }
                            if let Some(gain) = response.gain {
                                self.mixer.set_bus_gain(bus_name, gain);
                            }
                            if response.toggle_mute {
                                self.mixer.set_bus_muted(bus_name, !bus.is_some_and(|b| b.muted));
                            }
                        }
                    });
                    guide::target(ui.ctx(), "strips", strips.response.rect);
                    if self.selected_bus.is_none() {
                        ui.add_space(16.0);
                        ui.label(
                            egui::RichText::new("Click a channel to choose where it plays, its EQ, and which apps go in it.")
                                .color(theme::text_muted()),
                        );
                    }
                });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persistence.save_now(&self.mixer);
        self.colors_window.save_now();
    }
}

/// Shown instead of the mixer when its audio engine can't start (no sound
/// server to talk to, say), rather than closing without a word.
struct StartupError(String);

impl eframe::App for StartupError {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::same(28)))
            .show(ui, |ui| {
                ui.heading("Sonora couldn't start its audio");
                ui.label(egui::RichText::new(&self.0).color(theme::danger()));
                ui.add_space(8.0);
                ui.label(if cfg!(windows) {
                    "Check that Windows Audio is running (and that an output device is enabled), then open Sonora again."
                } else {
                    "Sonora needs PipeWire (with pipewire-pulse) or PulseAudio running. Start it, or install your                      distro's pipewire-pulse package, then open Sonora again."
                });
                ui.add_space(12.0);
                if ui.add(theme::primary_button("Quit")).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
    }
}

/// Whether there's an X server to use and the keyboard library winit needs
/// for it (desktops have it; minimal systems may only have Wayland's).
#[cfg(target_os = "linux")]
fn x11_usable() -> bool {
    const LIBRARY: &str = "libxkbcommon-x11.so.0";
    let dirs = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
    std::env::var_os("DISPLAY").is_some()
        && dirs
            .split(':')
            .filter(|dir| !dir.is_empty())
            .chain(["/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib", "/lib/x86_64-linux-gnu", "/lib64"])
            .any(|dir| std::path::Path::new(dir).join(LIBRARY).exists())
}

fn main() -> eframe::Result<()> {
    support::install_crash_reports();
    // Restarted by an update: the version before is still quitting.
    let after_update = std::env::args().any(|arg| arg == updates::UPDATED_ARG);
    let wait = if after_update { Duration::from_secs(60) } else { Duration::ZERO };
    let Some(_instance) = single_instance::acquire(wait) else {
        return Ok(());
    };
    #[cfg(windows)]
    let rename_notes = rename::move_from_sonar_rs();
    #[cfg(not(windows))]
    let rename_notes = Vec::new();
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("bundled icon.png is a valid PNG");
    // Started at sign-in: stay in the tray until opened.
    let background = std::env::args().any(|arg| arg == autostart::BACKGROUND_ARG);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([760.0, 560.0])
            .with_visible(!background)
            .with_icon(icon)
            .with_app_id("sonora"),
        // On Linux, prefer X11 (XWayland under Wayland): there a window can
        // be hidden to the tray and shown again.
        #[cfg(target_os = "linux")]
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            if x11_usable() {
                builder.with_x11();
            }
        })),
        ..Default::default()
    };
    eframe::run_native(
        single_instance::WINDOW_TITLE,
        options,
        Box::new(|cc| {
            theme::load(&cc.egui_ctx);
            #[cfg(target_os = "linux")]
            single_instance::listen(cc.egui_ctx.clone());
            match MixerApp::new(&cc.egui_ctx, background) {
                Ok(mut app) => {
                    app.config_notices.extend(rename_notes);
                    Ok(Box::new(app) as Box<dyn eframe::App>)
                }
                Err(error) => {
                    // Say so, even when started hidden at sign-in.
                    cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    Ok(Box::new(StartupError(error.message())))
                }
            }
        }),
    )
}
