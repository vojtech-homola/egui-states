use egui_states::{TransferProgress, TransferStatus};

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

pub(super) fn show_transfers(ui: &mut egui::Ui, state: &mut ViewState) {
    ui.collapsing("transfers", |ui| {
        let t = &state.schema.transfers;
        ui.label("Download<SampleInfo>: root.transfers.download");
        ui.horizontal(|ui| {
            for mebibytes in [1_u32, 100, 1000] {
                if ui.button(format!("download {mebibytes} MiB")).clicked() {
                    t.request_download.emit(mebibytes);
                }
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
        match &status {
            TransferStatus::Idle => {
                ui.label("idle");
                return;
            }
            TransferStatus::Offered => {
                ui.label(format!("{name}: offered"));
            }
            TransferStatus::Pending => {
                ui.label(format!("{name}: waiting"));
            }
            TransferStatus::Running => {
                ui.label(name);
                ui.add(
                    egui::ProgressBar::new(progress().fraction().unwrap_or(0.0)).show_percentage(),
                );
            }
            TransferStatus::Done => {
                ui.label(format!("{name}: done"));
            }
            TransferStatus::Failed(error) => {
                ui.label(format!("{name}: failed: {error}"));
            }
            _ => {}
        }
        match status {
            TransferStatus::Offered | TransferStatus::Pending | TransferStatus::Running => {
                if ui.button("cancel").clicked() {
                    cancel();
                }
            }
            TransferStatus::Done | TransferStatus::Failed(_) => {
                if ui.button("dismiss").clicked() {
                    clear();
                }
            }
            _ => {}
        }
    });
}
