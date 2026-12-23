use super::ViewState;

/// Shows the dialog the server asks while it is pending.
fn show_dialog(
    ctx: &egui::Context,
    dialog: &egui_states::Query<crate::state::queries::Dialog, bool>,
) {
    if !dialog.is_pending() {
        return;
    }
    // `read` marks the question as read, so `answer` answers this one and
    // not one the server sent in its place since.
    let answer = dialog.read(|question| {
        let mut answer = None;
        let modal = egui::Modal::new(egui::Id::unique("server dialog")).show(ctx, |ui| {
            ui.heading(&question.title);
            ui.label(&question.text);
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() {
                    answer = Some(true);
                }
                if question.confirm && ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
            });
        });
        if ctx.input(|input| input.key_pressed(egui::Key::Enter)) {
            answer = Some(true);
        }
        // Escape or a click outside the dialog cancels.
        if modal.should_close() {
            answer = Some(false);
        }
        answer
    });
    if let Some(Some(answer)) = answer {
        dialog.answer(answer);
    }
}

pub(super) fn show_queries(ui: &mut egui::Ui, state: &mut ViewState, active: bool) {
    let q = &state.schema.queries;
    show_dialog(ui.ctx(), &q.dialog);
    super::section(ui, active, "queries", |ui| {
        ui.label("Query<Dialog, bool>: root.queries.dialog");
        ui.label("The server asks a question and waits; the GUI shows it as a dialog.");
        ui.horizontal(|ui| {
            if ui.button("Ask for confirmation").clicked() {
                q.ask_confirm.emit(());
            }
            if ui.button("Send three notices").clicked() {
                q.send_notices.emit(());
            }
        });
        ui.label(format!("last answer: {}", q.last_answer.get()));
    });
}
