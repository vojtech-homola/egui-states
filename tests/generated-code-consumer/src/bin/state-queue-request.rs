use egui_states::Request;

#[derive(egui_states::State)]
struct Invalid {
    #[state(queue)]
    save: Request<String>,
}
fn main() {}
