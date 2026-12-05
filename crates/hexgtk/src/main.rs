mod ui;

use gtk::prelude::*;
use gtk::{Application, ApplicationWindow};

const APP_ID: &str = "io.hexforge.HexForge";

fn main() -> glib::ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|arg| arg == "--self-test-m3") {
        let Some(path) = args.get(2) else {
            eprintln!("usage: hexforge --self-test-m3 FILE");
            return glib::ExitCode::FAILURE;
        };
        return match ui::AppState::self_test_m3(path.into()) {
            Ok(()) => {
                println!("M3 self-test passed");
                glib::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("M3 self-test failed: {error}");
                glib::ExitCode::FAILURE
            }
        };
    }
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
