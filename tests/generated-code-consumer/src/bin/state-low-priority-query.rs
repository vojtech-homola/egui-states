#[derive(egui_states::State)]
struct Invalid {
    #[state(low_priority)]
    confirm: egui_states::Query<String, bool>,
}
fn main() {}
