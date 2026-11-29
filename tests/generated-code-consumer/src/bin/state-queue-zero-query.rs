#[derive(egui_states::State)]
struct Invalid {
    #[state(queue = 0)]
    confirm: egui_states::Query<String, bool>,
}
fn main() {}
