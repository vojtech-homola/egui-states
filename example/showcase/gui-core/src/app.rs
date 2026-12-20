use std::collections::BTreeMap;
use std::error::Error;

use eframe::{App, CreationContext};
use egui::{Color32, ColorImage};
use egui_states::{Client, ClientBuilder, ConnectionState, Reconnect, Role, Tls};

mod collections;
mod commands;
mod data;
mod helpers;
mod image;
mod queries;
mod requests;
mod sections;
mod transfers;

use crate::state::{ShowcaseState, sections::PrimaryChoice};

struct ViewState {
    schema: ShowcaseState,
    last_take_text: String,
    empty_take_count: u32,
    /// The newest lines of `root.value_take.take_log`.
    take_log: Vec<String>,
    number_signal_value: f64,
    enum_signal_value: PrimaryChoice,
    last_take_buffer: Vec<u8>,
    last_take_samples: Vec<f32>,
    last_multi_take_bytes: BTreeMap<u32, Vec<u8>>,
    last_multi_take_samples: BTreeMap<u32, Vec<f32>>,
    last_multi_take_nested: BTreeMap<u32, Vec<u16>>,
    last_offer_note: String,
    /// The summary of `root.data.samples`, computed only when it changed.
    samples_summary: String,
    command_inputs: commands::CommandInputs,
    request_inputs: requests::RequestInputs,
}

impl ViewState {
    fn new(schema: ShowcaseState) -> Self {
        Self {
            schema,
            last_take_text: String::new(),
            empty_take_count: 0,
            take_log: Vec::new(),
            number_signal_value: 0.0,
            enum_signal_value: PrimaryChoice::default(),
            last_take_buffer: Vec::new(),
            last_take_samples: Vec::new(),
            last_multi_take_bytes: BTreeMap::new(),
            last_multi_take_samples: BTreeMap::new(),
            last_multi_take_nested: BTreeMap::new(),
            last_offer_note: String::new(),
            samples_summary: "not set".to_string(),
            command_inputs: commands::CommandInputs::default(),
            request_inputs: requests::RequestInputs::default(),
        }
    }
}

pub struct MainApp {
    state: ViewState,
    client: Client,
    /// Retry the user's choice even if the server granted a different role.
    requested_role: Role,
}

impl MainApp {
    /// Creates the app, connecting to `host` (the default without one) on
    /// `port`, with TLS when `tls` is set. The server lists the client with
    /// `description`.
    pub fn create(
        cc: &CreationContext,
        port: u16,
        host: Option<String>,
        tls: Option<Tls>,
        description: &str,
    ) -> Result<Box<dyn App>, Box<dyn Error + Send + Sync>> {
        // After the first connect, the client connects again by itself when
        // the server restarts or the connection drops.
        let mut builder = ClientBuilder::<ShowcaseState>::new(cc.egui_ctx.clone(), port)
            .description(description)
            .reconnect(Reconnect::default());
        if let Some(host) = host {
            builder = builder.host(host);
        }
        if let Some(tls) = tls {
            builder = builder.tls(tls);
        }
        let (state, client) = builder.build();

        // Shown until the server sends its image; ignored if it already has.
        let placeholder = ColorImage::filled([256, 256], Color32::BLACK);
        state.image.image.initialize(placeholder)?;

        Ok(Box::new(Self {
            state: ViewState::new(state),
            client,
            requested_role: Role::Active,
        }))
    }
}

impl eframe::App for MainApp {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        poll_take_values(&mut self.state);

        egui::Panel::top("top-panel")
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let state = self.client.get_state();
                    let button = match state {
                        ConnectionState::NotConnected => egui::Button::new("Connect"),
                        ConnectionState::Connecting => egui::Button::new("Connecting…"),
                        ConnectionState::WaitingForApproval => {
                            egui::Button::new("Waiting for approval…")
                        }
                        ConnectionState::Connected => {
                            egui::Button::new("Connected").fill(egui::Color32::LIGHT_GREEN)
                        }
                        ConnectionState::Disconnected => {
                            egui::Button::new("Reconnect").fill(egui::Color32::LIGHT_RED)
                        }
                        // A click tries at once instead of after the delay.
                        ConnectionState::Reconnecting => {
                            egui::Button::new("Reconnecting…").fill(egui::Color32::LIGHT_YELLOW)
                        }
                        // `Failed` and any state added in the future.
                        _ => egui::Button::new("Retry").fill(egui::Color32::LIGHT_RED),
                    };
                    // An attempt in progress cannot be started again.
                    let attempting = matches!(
                        state,
                        ConnectionState::Connecting | ConnectionState::WaitingForApproval
                    );
                    let response = ui.add_enabled(!attempting, button);
                    let response = match self.client.last_error() {
                        Some(error) => response.on_hover_text(error),
                        None => response,
                    };
                    if response.clicked() {
                        self.client.connect_as(self.requested_role);
                    }
                    // Only the explicit role switch changes what we ask for.
                    let connected = state == ConnectionState::Connected;
                    if !connected {
                        let (label, role) = match self.requested_role {
                            Role::Active => ("Connect as viewer", Role::Passive),
                            Role::Passive => ("Connect as operator", Role::Active),
                        };
                        if ui
                            .add_enabled(!attempting, egui::Button::new(label))
                            .clicked()
                        {
                            self.requested_role = role;
                            self.client.connect_as(role);
                        }
                    }
                    if connected {
                        ui.label(match self.client.role() {
                            Role::Active => "operator",
                            Role::Passive => "viewer: read only",
                        });
                    }
                    if let Some(reason) = self.client.last_reason() {
                        ui.label(reason.to_string());
                    }
                });
            });

        egui::CentralPanel::default().show(ui, |ui| {
            let active = self.client.role() == Role::Active;
            egui::ScrollArea::vertical().show(ui, |ui| {
                show_content(ui, &mut self.state, active);
            });
        });
    }
}

fn poll_take_values(state: &mut ViewState) {
    transfers::poll_offers(state);

    if let Some(value) = state.schema.value_take.take_text.take() {
        state.last_take_text = value;
    }

    if state.schema.value_take.take_empty.take().is_some() {
        state.empty_take_count += 1;
    }

    // A queued take: every line of a burst, in order.
    while let Some(line) = state.schema.value_take.take_log.take() {
        state.take_log.push(line);
    }
    let excess = state.take_log.len().saturating_sub(8);
    state.take_log.drain(..excess);

    if let Some(value) = state.schema.data_take.take_buffer.take() {
        state.last_take_buffer = value;
    }

    if let Some(value) = state.schema.data_take.take_samples.take() {
        state.last_take_samples = value;
    }

    // Every key that arrived, without knowing the keys in advance.
    let multi = &state.schema.data_multi_take;
    while let Some((key, value)) = multi.bytes.take_next() {
        state.last_multi_take_bytes.insert(key, value);
    }
    while let Some((key, value)) = multi.samples.take_next() {
        state.last_multi_take_samples.insert(key, value);
    }
    while let Some((key, value)) = multi.nested.buffer.take_next() {
        state.last_multi_take_nested.insert(key, value);
    }
}

/// Viewers can open and close each section. Only the controls inside it
/// require the active role.
fn section<R>(
    ui: &mut egui::Ui,
    active: bool,
    title: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::CollapsingResponse<R> {
    ui.collapsing(title, |ui| {
        if !active {
            ui.disable();
        }
        contents(ui)
    })
}

fn show_content(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    sections::show_values(ui, state, active);
    ui.separator();
    sections::show_signals(ui, state, active);
    ui.separator();
    sections::show_statics(ui, state, active);
    ui.separator();
    data::show_value_take(ui, state, active);
    ui.separator();
    data::show_data_take(ui, state, active);
    ui.separator();
    sections::show_custom_values(ui, state, active);
    ui.separator();
    collections::show_value_vec(ui, state, active);
    ui.separator();
    collections::show_value_map(ui, state, active);
    ui.separator();
    data::show_data(ui, state, active);
    ui.separator();
    data::show_multi_data(ui, state, active);
    ui.separator();
    data::show_multi_data_take(ui, state, active);
    ui.separator();
    image::show_image_section(ui, state, active);
    ui.separator();
    transfers::show_transfers(ui, state, active);
    ui.separator();
    commands::show_commands(ui, state, active);
    ui.separator();
    requests::show_requests(ui, state, active);
    ui.separator();
    queries::show_queries(ui, state, active);
}

#[test]
fn viewers_can_open_sections_but_only_operators_can_edit() {
    egui::__run_test_ui(|ui| {
        // Inspect both the header and its controls in the same frame.
        ui.memory_mut(|memory| memory.set_everything_is_visible(true));
        for (title, active) in [("viewer", false), ("operator", true)] {
            let response = section(ui, active, title, |ui| ui.button("edit").enabled());
            assert!(response.header_response.enabled());
            assert_eq!(response.body_returned, Some(active));
        }
    });
}
