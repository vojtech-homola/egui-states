use egui_states::RequestStatus;

use super::ViewState;

/// What the GUI edits before it sends a request, and the last slow answer.
pub(super) struct RequestInputs {
    name: String,
    seconds: u32,
    last_slow: String,
}

impl Default for RequestInputs {
    fn default() -> Self {
        Self {
            name: "sample_name".to_string(),
            seconds: 3,
            last_slow: String::new(),
        }
    }
}

/// Shows where a request is.
fn show_status(ui: &mut egui::Ui, status: RequestStatus) {
    match status {
        RequestStatus::Idle => {
            ui.label("idle");
        }
        RequestStatus::Pending => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("pending");
            });
        }
        RequestStatus::Done => {
            ui.label("done");
        }
        RequestStatus::Failed(error) => {
            ui.colored_label(egui::Color32::LIGHT_RED, error.to_string());
        }
    }
}

pub(super) fn show_requests(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    super::section(ui, active, "requests", |ui| {
        let r = &state.schema.requests;
        let inputs = &mut state.request_inputs;

        ui.label("Request<String, Validation>: root.requests.validate");
        ui.label("The server answers with a Validation and rejects an empty name.");
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut inputs.name);
            let validate = egui::Button::new("Validate");
            if ui.add_enabled(!r.validate.is_busy(), validate).clicked() {
                r.validate.send(inputs.name.clone());
            }
        });
        show_status(ui, r.validate.status());
        // `read` looks at the answer without taking it, so it stays shown.
        if let Some(text) = r.validate.read(|validation| {
            let verdict = if validation.valid { "valid" } else { "invalid" };
            format!("{verdict}: {}", validation.message)
        }) {
            ui.label(text);
        }

        ui.separator();
        ui.label("Request<u32, String>: root.requests.slow");
        ui.label("The server waits before it answers; Cancel stops waiting at once.");
        ui.horizontal(|ui| {
            ui.add(
                egui::DragValue::new(&mut inputs.seconds)
                    .range(1..=10)
                    .suffix(" s"),
            );
            if ui
                .add_enabled(!r.slow.is_busy(), egui::Button::new("Send"))
                .clicked()
            {
                r.slow.send(inputs.seconds);
            }
            if ui
                .add_enabled(r.slow.is_busy(), egui::Button::new("Cancel"))
                .clicked()
            {
                r.slow.cancel();
            }
            if ui.button("Clear").clicked() {
                r.slow.clear();
                inputs.last_slow.clear();
            }
        });
        show_status(ui, r.slow.status());
        // `take` moves the answer out once; the GUI keeps it to show it.
        if let Some(answer) = r.slow.take() {
            inputs.last_slow = answer;
        }
        if !inputs.last_slow.is_empty() {
            ui.label(format!("last answer: {}", inputs.last_slow));
        }
        ui.label(format!(
            "finished on the server, answered or not: {}",
            r.slow_finished.get()
        ));
    });
}
