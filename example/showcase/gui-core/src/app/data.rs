use super::{
    ViewState,
    helpers::{preview_f32_slice, preview_slice, show_multi_data_preview},
};

pub(super) fn show_value_take(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    super::section(ui, active, "value_take", |ui| {
        ui.label("ValueTake<String>: root.value_take.take_text");
        ui.label(format!("last received: {}", state.last_take_text));

        ui.separator();

        ui.label("ValueTake<()>: root.value_take.take_empty");
        ui.label(format!("empty take count: {}", state.empty_take_count));

        ui.separator();

        ui.label("ValueTake<String>, queued: root.value_take.take_log");
        ui.label("Emit the empty signal: the server answers with three lines at once.");
        if state.take_log.is_empty() {
            ui.label("  (no lines yet)");
        }
        for line in &state.take_log {
            ui.label(format!("  {line}"));
        }
    });
}

pub(super) fn show_data_take(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    super::section(ui, active, "data_take", |ui| {
        ui.label("DataTake<u8>: root.data_take.take_buffer");
        let buffer_preview = preview_slice(&state.last_take_buffer);
        ui.label(format!(
            "last received: len = {}, preview = {}",
            state.last_take_buffer.len(),
            buffer_preview
        ));

        ui.separator();

        ui.label("DataTake<f32>: root.data_take.take_samples");
        let samples_preview = preview_f32_slice(&state.last_take_samples);
        ui.label(format!(
            "last received: len = {}, preview = {}",
            state.last_take_samples.len(),
            samples_preview
        ));
    });
}

/// A preview of `values` with their range.
fn summarize_f32(values: &[f32]) -> String {
    if values.is_empty() {
        return preview_f32_slice(values);
    }
    let min = values.iter().copied().fold(f32::INFINITY, f32::min);
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    format!(
        "{}, min = {min:.2}, max = {max:.2}",
        preview_f32_slice(values)
    )
}

/// Describes a Data buffer, which is `None` until the server sets it.
fn describe<T>(data: Option<&[T]>, preview: impl Fn(&[T]) -> String) -> String {
    match data {
        Some(data) => format!("len = {}, preview = {}", data.len(), preview(data)),
        None => "not set".to_string(),
    }
}

pub(super) fn show_data(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    super::section(ui, active, "data", |ui| {
        let bytes = state
            .schema
            .data
            .bytes
            .read(|data| describe(data, preview_slice));
        ui.label("Data<u8>: root.data.bytes");
        ui.label(bytes);

        ui.separator();

        // The summary of these 20,480 samples is computed only after the
        // server changed them, not on every frame.
        let samples = &state.schema.data.samples;
        if samples.take_changed() {
            state.samples_summary = samples.read(|data| describe(data, summarize_f32));
        }
        ui.label("Data<f32>: root.data.samples");
        ui.label(&state.samples_summary);

        ui.separator();

        // The header and the buffer are read together, so they always match.
        let (summary, measurement_preview) =
            state
                .schema
                .data
                .measurement
                .read_with_header(|entry| match entry {
                    Some((data, header)) => {
                        let summary = format!(
                            "{}: {} samples at {} Hz in {}",
                            header.label,
                            data.len(),
                            header.sample_rate,
                            header.unit
                        );
                        (summary, preview_f32_slice(data))
                    }
                    None => ("not set".to_string(), "[]".to_string()),
                });
        ui.label("Data<f32, Measurement>: root.data.measurement");
        ui.label(summary);
        ui.label(format!("preview = {measurement_preview}"));

        ui.separator();

        let buffer = state
            .schema
            .data
            .nested
            .buffer
            .read(|data| describe(data, preview_slice));
        ui.label("Nested Data<u16>: root.data.nested.buffer");
        ui.label(buffer);
    });
}

pub(super) fn show_multi_data(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    super::section(ui, active, "multi data", |ui| {
        let mut bytes_items = state.schema.multi_data.bytes.read_all(|data| {
            data.iter()
                .map(|(index, values)| (*index, values.len(), preview_slice(values)))
                .collect::<Vec<_>>()
        });
        bytes_items.sort_by_key(|(index, _, _)| *index);
        ui.label("DataMulti<u8>: root.multi_data.bytes");
        show_multi_data_preview(ui, &bytes_items);

        ui.separator();

        let mut samples_items = state.schema.multi_data.samples.read_all(|data| {
            data.iter()
                .map(|(index, values)| (*index, values.len(), preview_f32_slice(values)))
                .collect::<Vec<_>>()
        });
        samples_items.sort_by_key(|(index, _, _)| *index);
        ui.label("DataMulti<f32>: root.multi_data.samples");
        show_multi_data_preview(ui, &samples_items);

        ui.separator();

        let mut buffer_items = state.schema.multi_data.nested.buffer.read_all(|data| {
            data.iter()
                .map(|(index, values)| (*index, values.len(), preview_slice(values)))
                .collect::<Vec<_>>()
        });
        buffer_items.sort_by_key(|(index, _, _)| *index);
        ui.label("Nested DataMulti<u16>: root.multi_data.nested.buffer");
        show_multi_data_preview(ui, &buffer_items);
    });
}

pub(super) fn show_multi_data_take(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    super::section(ui, active, "multi_data_take", |ui| {
        ui.label("DataMultiTake<u8>: root.data_multi_take.bytes");
        for (index, values) in &state.last_multi_take_bytes {
            let preview = preview_slice(values);
            ui.label(format!(
                "  key {}: len = {}, preview = {}",
                index,
                values.len(),
                preview
            ));
        }
        if state.last_multi_take_bytes.is_empty() {
            ui.label("  (no takes yet)");
        }

        ui.separator();

        ui.label("DataMultiTake<f32>: root.data_multi_take.samples");
        for (index, values) in &state.last_multi_take_samples {
            let preview = preview_f32_slice(values);
            ui.label(format!(
                "  key {}: len = {}, preview = {}",
                index,
                values.len(),
                preview
            ));
        }
        if state.last_multi_take_samples.is_empty() {
            ui.label("  (no takes yet)");
        }

        ui.separator();

        ui.label("Nested DataMultiTake<u16>: root.data_multi_take.nested.buffer");
        for (index, values) in &state.last_multi_take_nested {
            let preview = preview_slice(values);
            ui.label(format!(
                "  key {}: len = {}, preview = {}",
                index,
                values.len(),
                preview
            ));
        }
        if state.last_multi_take_nested.is_empty() {
            ui.label("  (no takes yet)");
        }
    });
}
