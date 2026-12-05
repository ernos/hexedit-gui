mod ui;

use gtk::prelude::*;
use gtk::{Application, ApplicationWindow};

const APP_ID: &str = "io.hexforge.HexForge";

fn main() -> glib::ExitCode {
    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_ui);
    app.run()
}

fn build_ui(app: &Application) {
    let state = ui::AppState::new();
    let initial_file = std::env::var_os("HEXFORGE_TEST_FILE").map(Into::into);
    let window = ApplicationWindow::builder()
        .application(app)
        .title("HexForge")
        .default_width(1180)
        .default_height(760)
        .build();
    window.set_child(Some(&ui::build_main_window_with_path(
        &window,
        state,
        initial_file,
    )));
    window.present();
}
