//! COSMIC panel applet for the HP charge limiter daemon.
//!
//! The applet only talks to the root daemon over `/run/hp-charge-limit.sock`;
//! it never touches ACPI itself. Battery power figures are read unprivileged
//! from sysfs, purely to show an estimated time to the charge limit.

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use cosmic::app::{Core, Task};
use cosmic::iced::core::window;
use cosmic::iced::mouse;
use cosmic::iced::platform_specific::shell::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::time;
use cosmic::iced::window::Id;
use cosmic::iced::{Alignment, Color, Length, Limits, Point, Rectangle, Size, Subscription};
use cosmic::widget::{
    button, canvas, column, container, divider, dropdown, row, slider, space, text, toaster,
    toggler, tooltip, Toast, ToastId, Toasts,
};
use cosmic::{Element, Theme};

use crate::socket::{self, Status};

const ID: &str = "io.github.AceMythos.HpCosmicChargeLimit";
const BATTERY: &str = "/sys/class/power_supply/BAT0";
const SERVICE_COMMAND: &str = "sudo systemctl start hp-charge-limit";
const HISTORY_CAPACITY: usize = 600;
const POLL_SECONDS: u64 = 2;

/// Width of the popup in logical pixels. Fixed so the layout never reflows.
const POPUP_WIDTH: f32 = 360.0;

const PRESETS: [(&str, u32, u32); 3] = [
    ("Longevity", 60, 80),
    ("Balanced", 75, 80),
    ("Full", 95, 100),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Charging,
    Holding,
    OnBattery,
    Off,
    Unknown,
}

pub struct App {
    core: Core,
    popup: Option<Id>,
    status: Option<Status>,
    error: Option<String>,
    /// True while a slider is being dragged, so polls cannot move it.
    editing: bool,
    /// True while a write request is in flight.
    saving: bool,
    show_history: bool,
    /// Smoothed charge level used by the popup glyph.
    capacity_view: f32,
    estimate: Option<u32>,
    history: VecDeque<u8>,
    toasts: Toasts<Message>,
    last_update: Option<Instant>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            core: Core::default(),
            popup: None,
            status: None,
            error: None,
            editing: false,
            saving: false,
            show_history: false,
            capacity_view: 0.0,
            estimate: None,
            history: VecDeque::with_capacity(HISTORY_CAPACITY),
            toasts: Toasts::new(Message::CloseToast),
            last_update: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    TogglePopup,
    PopupClosed(Id),
    Refresh,
    Loaded(Result<Status, String>),
    Saved(Result<Status, String>),
    ToggleLimit(bool),
    StopChanged(f64),
    StartChanged(f64),
    Persist,
    ApplyPreset(usize),
    ToggleHistory,
    CopyCommand,
    Surface(cosmic::surface::Action<Message>),
    Frame,
    CloseToast(ToastId),
}

impl cosmic::Application for App {
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    type Message = Message;
    const APP_ID: &'static str = ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: Self::Flags) -> (Self, Task<Message>) {
        let app = App {
            core,
            ..Default::default()
        };
        (app, fetch())
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::TogglePopup => {
                return if let Some(popup_id) = self.popup.take() {
                    destroy_popup(popup_id)
                } else {
                    let new_id = Id::unique();
                    self.popup = Some(new_id);

                    let mut popup_settings = self.core.applet.get_popup_settings(
                        self.core.main_window_id().unwrap(),
                        new_id,
                        None,
                        None,
                        None,
                    );
                    popup_settings.positioner.size_limits = Limits::NONE
                        .max_width(POPUP_WIDTH)
                        .min_width(POPUP_WIDTH)
                        .min_height(1.0)
                        .max_height(800.0);

                    Task::batch([get_popup(popup_settings), fetch()])
                };
            }
            Message::PopupClosed(id) => {
                if self.popup.as_ref() == Some(&id) {
                    self.popup = None;
                    // A drag that ended outside the popup must still be saved.
                    if self.editing {
                        self.editing = false;
                        if let Some(status) = self.status.clone() {
                            self.saving = true;
                            return send(set_request(status.start, status.stop));
                        }
                    }
                }
            }
            Message::Refresh => return fetch(),
            Message::Loaded(result) => match result {
                Ok(status) => self.accept_status(status, true),
                Err(error) => {
                    // A single failed poll should not blank a working popup.
                    self.error = Some(error);
                }
            },
            Message::Saved(result) => {
                self.saving = false;
                self.editing = false;
                match result {
                    Ok(status) => self.accept_status(status, false),
                    Err(error) => {
                        let short = short_error(&error);
                        self.error = Some(error);
                        return self
                            .toasts
                            .push(Toast::new(short).duration(Duration::from_secs(4)))
                            .map(cosmic::Action::App);
                    }
                }
            }
            Message::ToggleLimit(enabled) => {
                if let Some(status) = &mut self.status {
                    status.enabled = enabled;
                }
                self.saving = true;
                return send(format!(r#"{{"cmd":"enable","value":{enabled}}}"#));
            }
            Message::StopChanged(value) => {
                if let Some(status) = &mut self.status {
                    let lowest = (status.start + 1).min(100);
                    status.stop = (value.round() as u32).min(100).max(lowest);
                    self.editing = true;
                }
            }
            Message::StartChanged(value) => {
                if let Some(status) = &mut self.status {
                    status.start = (value.round() as u32).min(status.stop.saturating_sub(1));
                    self.editing = true;
                }
            }
            Message::Persist => {
                self.editing = false;
                if let Some(status) = &self.status {
                    self.saving = true;
                    return send(set_request(status.start, status.stop));
                }
            }
            Message::ApplyPreset(index) => {
                let Some(&(_, start, stop)) = PRESETS.get(index) else {
                    return Task::none();
                };
                if let Some(status) = &mut self.status {
                    status.start = start;
                    status.stop = stop;
                }
                self.editing = false;
                self.saving = true;
                return send(set_request(start, stop));
            }
            Message::ToggleHistory => {
                self.show_history = !self.show_history;
            }
            Message::CopyCommand => {
                let command = if Path::new("/proc/acpi/call").exists() {
                    SERVICE_COMMAND.to_string()
                } else {
                    module_fix_command(&kernel_release())
                };
                return cosmic::iced::clipboard::write(command);
            }
            Message::Surface(action) => {
                return cosmic::task::message(cosmic::Action::Surface(action));
            }
            Message::Frame => {
                if let Some(status) = &self.status {
                    let target = status.capacity.unwrap_or(0) as f32;
                    let difference = target - self.capacity_view;
                    if difference.abs() < 0.25 {
                        self.capacity_view = target;
                    } else {
                        self.capacity_view += difference * 0.22;
                    }
                }
            }
            Message::CloseToast(id) => self.toasts.remove(id),
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let capacity = self.status.as_ref().and_then(|status| status.capacity);
        let label = capacity
            .map(|value| format!("{value}%"))
            .unwrap_or_else(|| "—".to_string());
        let enabled = self.status.as_ref().is_some_and(|status| status.enabled);

        let glyph = canvas::Canvas::<PanelGlyph, Message, Theme>::new(PanelGlyph {
            capacity: capacity.map(|value| value as f32),
            stop: self
                .status
                .as_ref()
                .map_or(100.0, |status| status.stop as f32),
            enabled,
        })
        .width(Length::Fixed(26.0))
        .height(Length::Fixed(16.0));

        let content = row![glyph, text::body(label)]
            .spacing(6)
            .align_y(Alignment::Center);

        let button = button::custom(content)
            .class(cosmic::theme::Button::AppletIcon)
            .on_press_down(Message::TogglePopup)
            .padding([4, 8]);

        let tip = tooltip::tooltip(
            button,
            text::caption(self.panel_tooltip()),
            tooltip::Position::Bottom,
        );

        self.core.applet.autosize_window(tip).into()
    }

    fn view_window(&self, id: Id) -> Element<'_, Message> {
        // Use COSMIC's native popup surface so its theme, corner radius,
        // border, and compositor frosting settings apply to the applet.
        self.core
            .applet
            .popup_container(toaster(&self.toasts, self.popup_body(id)))
            .into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions =
            vec![time::every(Duration::from_secs(POLL_SECONDS)).map(|_| Message::Refresh)];
        if self.popup.is_some() && self.animating() {
            subscriptions.push(cosmic::iced::window::frames().map(|_| Message::Frame));
        }
        Subscription::batch(subscriptions)
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}

impl App {
    fn phase(&self) -> Phase {
        self.status.as_ref().map_or(Phase::Unknown, phase_of)
    }

    fn animating(&self) -> bool {
        self.status.as_ref().is_some_and(|status| {
            let target = status.capacity.unwrap_or(0) as f32;
            (target - self.capacity_view).abs() > 0.2
        })
    }

    fn accept_status(&mut self, mut status: Status, keep_local: bool) {
        if keep_local && (self.editing || self.saving) {
            if let Some(local) = &self.status {
                status.start = local.start;
                status.stop = local.stop;
            }
        }

        if self.last_update.is_none() || self.popup.is_none() {
            self.capacity_view = status.capacity.unwrap_or(0) as f32;
        }

        if let Some(capacity) = status.capacity {
            self.history.push_back(capacity.min(100) as u8);
            while self.history.len() > HISTORY_CAPACITY {
                self.history.pop_front();
            }
        }

        self.estimate = match phase_of(&status) {
            Phase::Charging => minutes_to_stop(status.capacity.unwrap_or(0), status.stop),
            _ => None,
        };

        self.status = Some(status);
        self.error = None;
        self.last_update = Some(Instant::now());
    }

    fn subtitle(&self, status: &Status) -> String {
        match self.phase() {
            Phase::Off => "Charge limit off".to_string(),
            Phase::OnBattery => format!("Charge limit: {}%", status.stop),
            Phase::Holding => format!("Charging resumes at {}%", status.start),
            Phase::Charging => match self.estimate {
                Some(minutes) => format!("{minutes} min until {}%", status.stop),
                None => format!("Charging to {}%", status.stop),
            },
            Phase::Unknown => "Firmware state unavailable".to_string(),
        }
    }

    fn panel_tooltip(&self) -> String {
        match &self.status {
            Some(status) => {
                let capacity = status
                    .capacity
                    .map_or_else(|| "—".to_string(), |value| format!("{value}%"));
                if status.enabled {
                    format!(
                        "{} {capacity} · holds at {}% · resumes at {}%",
                        phase_word(self.phase()),
                        status.stop,
                        status.start
                    )
                } else {
                    format!("Charge limit off · {capacity}")
                }
            }
            None => "Charge limit · daemon unreachable".to_string(),
        }
    }

    fn popup_body(&self, window_id: Id) -> Element<'_, Message> {
        let Some(status) = &self.status else {
            return self.offline_body();
        };

        let theme = cosmic::theme::active();
        let cosmic = theme.cosmic();
        let warning: Color = cosmic.warning_color().into();
        let on_bg: Color = cosmic.on_bg_color().into();
        let muted = move |alpha: f32| Color::from_rgba(on_bg.r, on_bg.g, on_bg.b, alpha);

        let phase = self.phase();
        let capacity = status
            .capacity
            .map_or_else(|| "—".to_string(), |value| format!("{value}%"));
        let title = format!("{capacity} · {}", phase_word(phase));

        let glyph = canvas::Canvas::<StatusGlyph, Message, Theme>::new(StatusGlyph {
            capacity: status.capacity.map(|_| self.capacity_view),
            stop: status.stop as f32,
            enabled: status.enabled,
        })
        .width(Length::Fixed(64.0))
        .height(Length::Fixed(46.0));

        let status_header = container(
            row![
                glyph,
                column![
                    text(title).size(24),
                    text(self.subtitle(status))
                        .size(14)
                        .class(cosmic::theme::Text::Color(muted(0.78))),
                ]
                .spacing(2),
            ]
            .spacing(16)
            .align_y(Alignment::Center),
        )
        .padding([2, 0, 20, 0])
        .width(Length::Fill);

        let limit_row = container(
            row![
                text("Charge limit").size(15),
                space::horizontal(),
                toggler(status.enabled).on_toggle(Message::ToggleLimit),
            ]
            .align_y(Alignment::Center),
        )
        .padding([15, 0, 15, 0])
        .width(Length::Fill);

        let stop_min = (status.start + 1).min(100) as f64;
        let stop_value = (status.stop as f64).clamp(stop_min, 100.0);
        let start_max = status.stop.saturating_sub(1) as f64;
        let start_value = (status.start as f64).clamp(0.0, start_max.max(0.0));

        let stop_control = column![
            row![
                text("Stop charging at").size(15),
                space::horizontal(),
                text(format!("{}%", status.stop))
                    .size(15)
                    .class(cosmic::theme::Text::Color(muted(0.95))),
            ]
            .align_y(Alignment::Center),
            slider(stop_min..=100.0, stop_value, Message::StopChanged)
                .step(1.0)
                .width(Length::Fill)
                .on_release(Message::Persist),
        ]
        .spacing(2);

        let start_control = column![
            row![
                text("Resume charging at").size(15),
                space::horizontal(),
                text(format!("{}%", status.start))
                    .size(15)
                    .class(cosmic::theme::Text::Color(muted(0.95))),
            ]
            .align_y(Alignment::Center),
            slider(0.0..=start_max.max(0.0), start_value, Message::StartChanged)
                .step(1.0)
                .width(Length::Fill)
                .on_release(Message::Persist),
        ]
        .spacing(2);

        let preset_names: Vec<&str> = PRESETS.iter().map(|preset| preset.0).collect();
        let selected_preset = PRESETS
            .iter()
            .position(|(_, start, stop)| *start == status.start && *stop == status.stop);
        let preset_dropdown = dropdown::popup_dropdown(
            preset_names,
            selected_preset,
            Message::ApplyPreset,
            window_id,
            Message::Surface,
            |message| message,
        )
        .placeholder("Custom")
        .width(Length::Fixed(150.0))
        .text_size(14.0);

        let preset_row = container(
            row![
                text("Preset").size(15),
                space::horizontal(),
                preset_dropdown,
            ]
            .align_y(Alignment::Center),
        )
        .padding([3, 0, 14, 0])
        .width(Length::Fill);

        let controls =
            container(column![limit_row, stop_control, start_control, preset_row].spacing(10))
                .padding([0, 0, 12, 0])
                .width(Length::Fill);

        let chevron = if self.show_history { "▴" } else { "▾" };
        let history_button = button::custom(
            row![
                text("Battery history").size(15),
                space::horizontal(),
                text(chevron)
                    .size(12)
                    .class(cosmic::theme::Text::Color(muted(0.65))),
            ]
            .align_y(Alignment::Center),
        )
        .class(cosmic::theme::Button::Text)
        .width(Length::Fill)
        .padding([12, 0])
        .on_press(Message::ToggleHistory);

        let mut body = column![
            status_header,
            divider::horizontal::default(),
            controls,
            divider::horizontal::default(),
            history_button,
        ];

        if self.show_history {
            let history = container(
                column![
                    canvas::Canvas::<History<'_>, Message, Theme>::new(History {
                        samples: &self.history,
                        phase,
                        enabled: status.enabled,
                    })
                    .width(Length::Fill)
                    .height(Length::Fixed(64.0)),
                    row![
                        text::caption("20 min ago")
                            .size(12)
                            .class(cosmic::theme::Text::Color(muted(0.68))),
                        space::horizontal(),
                        text::caption("Now")
                            .size(12)
                            .class(cosmic::theme::Text::Color(muted(0.68))),
                    ]
                    .align_y(Alignment::Center),
                    self.footer_row(status, muted),
                ]
                .spacing(5),
            )
            .padding([2, 0, 10, 0])
            .width(Length::Fill);
            body = body.push(history);
        }

        if let Some(error) = &self.error {
            body = body.push(
                container(
                    row![
                        text("⚠")
                            .size(14)
                            .class(cosmic::theme::Text::Color(warning)),
                        text::caption(error.clone())
                            .size(12)
                            .width(Length::Fill)
                            .class(cosmic::theme::Text::Color(warning)),
                        button::text("Retry").on_press(Message::Refresh),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([10, 0, 0, 0])
                .width(Length::Fill),
            );
        }

        container(body)
            .padding([22, 22, 10, 22])
            .width(Length::Fill)
            .into()
    }

    fn footer_row<'a>(
        &'a self,
        status: &'a Status,
        muted: impl Fn(f32) -> Color + 'a,
    ) -> Element<'a, Message> {
        let note = if self.saving {
            "Saving…".to_string()
        } else {
            match self.last_update {
                Some(update) => {
                    let seconds = update.elapsed().as_secs();
                    if seconds < 2 {
                        "Updated just now".to_string()
                    } else {
                        format!("Updated {seconds}s ago")
                    }
                }
                None => "Waiting for the daemon".to_string(),
            }
        };

        let firmware = match (status.mode, status.mode_name.as_deref()) {
            (Some(mode), Some(name)) => format!(
                "Firmware: {name} (0x{mode:02x})\nBattery: {}\nSocket: {}",
                status.status,
                socket::SOCKET_PATH
            ),
            (Some(mode), None) => format!(
                "Firmware: 0x{mode:02x}\nBattery: {}\nSocket: {}",
                status.status,
                socket::SOCKET_PATH
            ),
            _ => format!(
                "Firmware state unavailable\nBattery: {}\nSocket: {}",
                status.status,
                socket::SOCKET_PATH
            ),
        };

        row![
            text::caption(note)
                .size(11)
                .class(cosmic::theme::Text::Color(muted(0.6))),
            space::horizontal(),
            tooltip::tooltip(
                text::caption(format!("Checks every {}s", status.interval))
                    .size(11)
                    .class(cosmic::theme::Text::Color(muted(0.6))),
                text::caption(firmware),
                tooltip::Position::Top,
            ),
        ]
        .align_y(Alignment::Center)
        .into()
    }

    fn offline_body(&self) -> Element<'_, Message> {
        let theme = cosmic::theme::active();
        let cosmic = theme.cosmic();
        let warning: Color = cosmic.warning_color().into();
        let on_bg: Color = cosmic.on_bg_color().into();
        let muted = Color::from_rgba(on_bg.r, on_bg.g, on_bg.b, 0.72);

        let mut body = if !Path::new("/proc/acpi/call").exists() {
            let kernel = kernel_release();
            column![
                text("Kernel module missing").size(24),
                text(format!("acpi_call is not loaded for kernel {kernel}."))
                    .size(14)
                    .class(cosmic::theme::Text::Color(muted)),
                divider::horizontal::default(),
                text("Install the matching headers, rebuild the module, then load it.")
                    .size(14)
                    .class(cosmic::theme::Text::Color(muted)),
                text::monotext(format!(
                    "sudo apt install linux-headers-{kernel} && sudo dkms autoinstall -m acpi-call -k {kernel} && sudo modprobe acpi_call"
                ))
                .size(12)
                .class(cosmic::theme::Text::Color(muted)),
                row![
                    button::standard("Retry").on_press(Message::Refresh),
                    button::text("Copy command").on_press(Message::CopyCommand),
                ]
                .spacing(8),
            ]
        } else {
            column![
                text("Service offline").size(24),
                text("Can’t reach the charge limiter.")
                    .size(14)
                    .class(cosmic::theme::Text::Color(muted)),
                divider::horizontal::default(),
                text("Start the background service, then try again.")
                    .size(14)
                    .class(cosmic::theme::Text::Color(muted)),
                row![
                    button::standard("Retry").on_press(Message::Refresh),
                    button::text("Copy command").on_press(Message::CopyCommand),
                ]
                .spacing(8),
                text::monotext(SERVICE_COMMAND)
                    .size(12)
                    .class(cosmic::theme::Text::Color(muted)),
            ]
        }
        .spacing(12);

        if let Some(error) = &self.error {
            body = body.push(
                text::caption(error.clone())
                    .size(12)
                    .class(cosmic::theme::Text::Color(warning)),
            );
        }

        container(body)
            .padding([22, 22, 16, 22])
            .width(Length::Fill)
            .into()
    }
}

fn phase_of(status: &Status) -> Phase {
    if !status.enabled {
        return Phase::Off;
    }
    if !status.ac {
        return Phase::OnBattery;
    }
    if status.mode == Some(0x04)
        || status
            .capacity
            .is_some_and(|capacity| capacity >= status.stop)
    {
        Phase::Holding
    } else {
        Phase::Charging
    }
}

fn phase_word(phase: Phase) -> &'static str {
    match phase {
        Phase::Charging => "Charging",
        Phase::Holding => "Holding",
        Phase::OnBattery => "On battery",
        Phase::Off => "Off",
        Phase::Unknown => "Unknown",
    }
}

fn set_request(start: u32, stop: u32) -> String {
    format!(r#"{{"cmd":"set","start":{start},"stop":{stop}}}"#)
}

fn short_error(error: &str) -> String {
    let line = error.lines().next().unwrap_or(error).trim();
    if line.chars().count() > 64 {
        format!("{}…", line.chars().take(63).collect::<String>())
    } else {
        line.to_string()
    }
}

fn read_u64(path: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn kernel_release() -> String {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|release| release.trim().to_string())
        .ok()
        .filter(|release| !release.is_empty())
        .unwrap_or_else(|| "the running kernel".to_string())
}

fn module_fix_command(kernel: &str) -> String {
    format!(
        "sudo apt install linux-headers-{kernel}\nsudo dkms autoinstall -m acpi-call -k {kernel}\nsudo modprobe acpi_call"
    )
}

fn minutes_to_stop(capacity: u32, stop: u32) -> Option<u32> {
    if stop <= capacity {
        return None;
    }
    let full = read_u64(&format!("{BATTERY}/energy_full"))?;
    let power = read_u64(&format!("{BATTERY}/power_now"))?;
    if full == 0 || power == 0 {
        return None;
    }
    let seconds = (stop - capacity) as f64 / 100.0 * full as f64 / power as f64 * 3600.0;
    Some(((seconds / 60.0).round() as u32).max(1))
}

fn muted(theme: &Theme, alpha: f32) -> Color {
    let on: Color = theme.cosmic().on_bg_color().into();
    Color::from_rgba(on.r, on.g, on.b, alpha)
}

fn phase_color(theme: &Theme, phase: Phase) -> Color {
    match phase {
        Phase::Charging => theme.cosmic().accent_color().into(),
        Phase::Holding => theme.cosmic().success_color().into(),
        Phase::OnBattery => muted(theme, 0.82),
        Phase::Off => muted(theme, 0.55),
        Phase::Unknown => muted(theme, 0.5),
    }
}

// ---------------------------------------------------------------------------
// Surface styling
// ---------------------------------------------------------------------------

fn base_color(theme: &Theme) -> Color {
    theme.cosmic().background(theme.transparent).base.into()
}

fn on_color(theme: &Theme) -> Color {
    theme.cosmic().background(theme.transparent).on.into()
}

/// Foreground color at a given opacity over the themed background.
fn on_alpha(theme: &Theme, alpha: f32) -> Color {
    let on = on_color(theme);
    Color::from_rgba(on.r, on.g, on.b, alpha)
}

fn fetch() -> Task<Message> {
    Task::perform(
        async {
            tokio::task::spawn_blocking(|| socket::call(r#"{"cmd":"status"}"#))
                .await
                .map_err(|error| error.to_string())?
        },
        |result| cosmic::Action::App(Message::Loaded(result)),
    )
}

fn send(request: String) -> Task<Message> {
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || socket::call(&request))
                .await
                .map_err(|error| error.to_string())?
        },
        |result| cosmic::Action::App(Message::Saved(result)),
    )
}

// ---------------------------------------------------------------------------
// Panel glyph: a compact monochrome battery with a tab marking the limit.
// ---------------------------------------------------------------------------

struct PanelGlyph {
    capacity: Option<f32>,
    stop: f32,
    enabled: bool,
}

impl canvas::Program<Message, Theme> for PanelGlyph {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::iced::Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let color = on_color(theme);

        let stroke = canvas::Stroke::default()
            .with_width(2.0)
            .with_color(color)
            .with_line_cap(canvas::LineCap::Round);
        let body = canvas::Path::new(|builder| {
            builder.rounded_rectangle(Point::new(1.0, 2.0), Size::new(21.0, 12.0), 3.0.into())
        });
        frame.stroke(&body, stroke);

        let terminal = canvas::Path::new(|builder| {
            builder.move_to(Point::new(25.0, 6.0));
            builder.line_to(Point::new(25.0, 10.0));
        });
        frame.stroke(&terminal, stroke);

        if let Some(capacity) = self.capacity {
            let width = 15.0 * (capacity / 100.0).clamp(0.0, 1.0);
            if width > 0.0 {
                let bevel = 3.0_f32.min(width * 0.5);
                let fill = canvas::Path::new(|builder| {
                    builder.move_to(Point::new(4.0, 5.0));
                    builder.line_to(Point::new(4.0 + width - bevel, 5.0));
                    builder.line_to(Point::new(4.0 + width, 8.0));
                    builder.line_to(Point::new(4.0 + width, 11.0));
                    builder.line_to(Point::new(4.0, 11.0));
                    builder.close();
                });
                frame.fill(&fill, color);
            }
        }

        if self.enabled {
            let x = 4.0 + 15.0 * (self.stop / 100.0).clamp(0.0, 1.0);
            let marker = canvas::Path::new(|builder| {
                builder.move_to(Point::new(x - 2.0, 0.0));
                builder.line_to(Point::new(x + 2.0, 0.0));
                builder.line_to(Point::new(x + 2.0, 4.0));
                builder.line_to(Point::new(x, 6.0));
                builder.line_to(Point::new(x - 2.0, 4.0));
                builder.close();
            });
            frame.fill(&marker, color);
        }

        vec![frame.into_geometry()]
    }
}

// ---------------------------------------------------------------------------
// Popup status glyph: an outlined battery with charge and a limit marker.
// ---------------------------------------------------------------------------

struct StatusGlyph {
    capacity: Option<f32>,
    stop: f32,
    enabled: bool,
}

impl canvas::Program<Message, Theme> for StatusGlyph {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::iced::Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let accent: Color = theme.cosmic().accent_color().into();
        let base = base_color(theme);
        let stroke = canvas::Stroke::default()
            .with_width(2.6)
            .with_color(accent)
            .with_line_cap(canvas::LineCap::Round);

        let body = canvas::Path::new(|builder| {
            builder.rounded_rectangle(Point::new(3.0, 7.0), Size::new(52.0, 32.0), 6.0.into())
        });
        frame.stroke(&body, stroke);
        let terminal = canvas::Path::new(|builder| {
            builder.move_to(Point::new(60.0, 18.0));
            builder.line_to(Point::new(60.0, 28.0));
        });
        frame.stroke(&terminal, stroke);

        if let Some(capacity) = self.capacity {
            let width = 42.0 * (capacity / 100.0).clamp(0.0, 1.0);
            if width > 0.0 {
                let fill = canvas::Path::new(|builder| {
                    builder.rounded_rectangle(
                        Point::new(8.0, 12.0),
                        Size::new(width, 22.0),
                        2.0.into(),
                    )
                });
                frame.fill(&fill, accent);
            }
        }

        if self.enabled {
            let x = 8.0 + 42.0 * (self.stop / 100.0).clamp(0.0, 1.0);
            let marker = canvas::Path::new(|builder| {
                builder.move_to(Point::new(x - 5.0, 1.0));
                builder.line_to(Point::new(x + 5.0, 1.0));
                builder.line_to(Point::new(x + 5.0, 10.0));
                builder.line_to(Point::new(x, 16.0));
                builder.line_to(Point::new(x - 5.0, 10.0));
                builder.close();
            });
            frame.fill(&marker, accent);
            frame.stroke(
                &marker,
                canvas::Stroke::default().with_width(1.5).with_color(base),
            );
        }

        vec![frame.into_geometry()]
    }
}

// ---------------------------------------------------------------------------
// History: the last 20 minutes of charge, drawn as a quiet line chart.
// ---------------------------------------------------------------------------

struct History<'a> {
    samples: &'a VecDeque<u8>,
    phase: Phase,
    enabled: bool,
}

impl canvas::Program<Message, Theme> for History<'_> {
    type State = ();

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::iced::Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());

        let width = bounds.width;
        let height = bounds.height;
        let pad = 3.0;
        let inner = (height - pad * 2.0).max(1.0);
        let color = if self.enabled {
            phase_color(theme, self.phase)
        } else {
            muted(theme, 0.55)
        };
        let len = self.samples.len();
        if len == 0 {
            return vec![frame.into_geometry()];
        }

        // Scale to the observed range instead of 0-100%. A flat 79% series
        // would otherwise render as a solid block pinned to the top edge.
        let min = *self.samples.iter().min().unwrap_or(&0) as f32;
        let max = *self.samples.iter().max().unwrap_or(&0) as f32;
        let spread = (max - min).max(1.0);
        let margin = (spread * 0.35).max(1.0);
        let low = (min - margin).clamp(0.0, 100.0);
        let high = (max + margin).clamp(0.0, 100.0);
        let range = (high - low).max(1.0);

        let point = |index: usize, value: u8| -> Point {
            let x = if len <= 1 {
                width / 2.0
            } else {
                width * index as f32 / (len - 1) as f32
            };
            let ratio = ((value as f32 - low) / range).clamp(0.0, 1.0);
            Point::new(x, pad + inner * (1.0 - ratio))
        };

        // Two quiet guides frame the trace without turning it into a dashboard.
        for step in [0.0f32, 1.0] {
            let y = pad + inner * step;
            let guide = canvas::Path::new(|builder| {
                builder.move_to(Point::new(0.0, y));
                builder.line_to(Point::new(width, y));
            });
            frame.stroke(
                &guide,
                canvas::Stroke::default()
                    .with_width(1.0)
                    .with_color(on_alpha(theme, 0.16)),
            );
        }

        if len == 1 {
            let dot = canvas::Path::circle(point(0, self.samples[0]), 2.5);
            frame.fill(&dot, color);
        } else {
            let line = canvas::Path::new(|builder| {
                for (index, value) in self.samples.iter().enumerate() {
                    let position = point(index, *value);
                    if index == 0 {
                        builder.move_to(position);
                    } else {
                        builder.line_to(position);
                    }
                }
            });
            frame.stroke(
                &line,
                canvas::Stroke::default().with_width(2.0).with_color(color),
            );
        }

        vec![frame.into_geometry()]
    }
}
