#[derive(egui_states::State)]
struct Invalid {
    #[state(init = ())]
    confirm: egui_states::Query<String, bool>,
}
fn main() {}
