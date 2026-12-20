use egui_states::{RequestStatus, TransferProgress, TransferStatus};

use super::ViewState;

/// Reads the note of the server's offer; called every frame, so the note is
/// kept while this section is collapsed, too. The offer itself waits on the
/// endpoint until the user answers it.
pub(super) fn poll_offers(state: &mut ViewState) {
    if let Some(note) = state
        .schema
        .transfers
        .download
        .read_offer(|offer| offer.meta().note.clone())
    {
        state.last_offer_note = note;
    }
}

pub(super) fn show_transfers(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    super::section(ui, active, "transfers", |ui| {
        let t = &state.schema.transfers;
        ui.label("Download<SampleInfo>: root.transfers.download");
        ui.horizontal(|ui| {
            let request = &t.request_download;
            for mebibytes in [1_u32, 100, 1000] {
                if ui.button(format!("download {mebibytes} MiB")).clicked() {
                    // The answer of the last click is not needed any more.
                    request.clear();
                    request.send(mebibytes);
                }
            }
            match request.status() {
                RequestStatus::Pending => {
                    ui.spinner();
                }
                RequestStatus::Done => {
                    ui.label("offered");
                }
                RequestStatus::Failed(error) => {
                    ui.label(format!("not offered: {error}"));
                }
                _ => {}
            }
        });
        if !state.last_offer_note.is_empty() {
            ui.label(format!("offer note: {}", state.last_offer_note));
        }
        let download = &t.download;
        download.read_offer(|offer| {
            ui.horizontal(|ui| {
                let mebibytes = offer.total_size().unwrap_or(0) / (1024 * 1024);
                ui.label(format!("offered: {} ({mebibytes} MiB)", offer.name()));
                // A native client asks where to save the file; a browser
                // hands it to its download manager.
                if ui.button("save…").clicked() {
                    download.accept_with_dialog();
                }
                if ui.button("reject").clicked() {
                    download.reject("rejected in the GUI");
                }
            });
        });
        show_status(
            ui,
            &download.name(),
            download.status(),
            || download.progress(),
            || download.cancel(),
            || download.clear(),
        );

        ui.separator();

        ui.label("Upload: root.transfers.upload");
        ui.add_enabled_ui(!t.upload.is_busy(), |ui| {
            ui.horizontal(|ui| {
                if ui.button("upload 8 MiB").clicked() {
                    let data = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
                    t.upload.send_bytes(data, "upload.bin", ());
                }
                // The servers keep an upload in memory, up to 64 MiB.
                if ui.button("upload a file…").clicked() {
                    t.upload.send_file_with_dialog_config(
                        |dialog| dialog.set_title("Upload a file to the server"),
                        (),
                    );
                }
            });
        });
        let upload = &t.upload;
        show_status(
            ui,
            &upload.name(),
            upload.status(),
            || upload.progress(),
            || upload.cancel(),
            || upload.clear(),
        );
        ui.label(format!("server: {}", t.upload_result.get()));
    });
}

/// Shows where an endpoint stands, with a button to stop a transfer or to
/// dismiss its result.
fn show_status(
    ui: &mut egui::Ui,
    name: &str,
    status: TransferStatus,
    progress: impl FnOnce() -> TransferProgress,
    cancel: impl FnOnce(),
    clear: impl FnOnce(),
) {
    ui.horizontal(|ui| {
        // A file is still being picked, or nothing was sent: no name yet.
        let named = |text: &str| match name {
            "" => text.to_string(),
            name => format!("{name}: {text}"),
        };
        match &status {
            TransferStatus::Idle => {
                ui.label("idle");
                return;
            }
            TransferStatus::Offered => {
                ui.label(named("offered"));
            }
            TransferStatus::Pending => {
                ui.label(named("waiting"));
            }
            TransferStatus::Running => {
                ui.label(name);
                // A fixed width leaves room for the cancel button.
                ui.add(
                    egui::ProgressBar::new(progress().fraction().unwrap_or(0.0))
                        .desired_width(240.0)
                        .show_percentage(),
                );
            }
            TransferStatus::Done => {
                ui.label(named("done"));
            }
            TransferStatus::Failed(error) => {
                ui.label(named(&format!("failed: {error}")));
            }
            _ => {}
        }
        let busy = matches!(
            status,
            TransferStatus::Offered | TransferStatus::Pending | TransferStatus::Running
        );
        if busy && ui.button("cancel").clicked() {
            cancel();
        }
        let finished = matches!(status, TransferStatus::Done | TransferStatus::Failed(_));
        if finished && ui.button("dismiss").clicked() {
            clear();
        }
    });
}
