use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use gdk::Key;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{
    Align, ApplicationWindow, Box as GtkBox, Button, Entry, FileChooserAction, FileChooserNative,
    Label, Orientation, PolicyType, ResponseType, ScrolledWindow, Separator, Widget,
};
use hexcore::{ByteSource, EditableDocument, SearchEngine};

const BYTES_PER_ROW: usize = 16;
const ROW_HEIGHT: f32 = 20.0;
const GUTTER_WIDTH: f32 = 92.0;
const HEX_CELL_WIDTH: f32 = 25.0;
const ASCII_CELL_WIDTH: f32 = 10.0;
const LEFT_PAD: f32 = 12.0;
const TOP_PAD: f32 = 8.0;

#[derive(Clone)]
pub struct AppState {
    inner: Rc<RefCell<DocumentState>>,
}

struct DocumentState {
    document: Option<Arc<std::sync::Mutex<EditableDocument>>>,
    path: Option<PathBuf>,
    file_len: u64,
    top_row: u64,
    caret: u64,
    nibble_high: bool,
    highlighter: Option<u64>,
    adjustment: Option<gtk::Adjustment>,
    status: Option<Label>,
    title_label: Option<Label>,
    save_button: Option<Button>,
    undo_button: Option<Button>,
    redo_button: Option<Button>,
    worker_generation: u64,
    cancel: Option<Arc<AtomicBool>>,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(DocumentState {
                document: None,
                path: None,
                file_len: 0,
                top_row: 0,
                caret: 0,
                nibble_high: true,
                highlighter: None,
                adjustment: None,
                status: None,
                title_label: None,
                save_button: None,
                undo_button: None,
                redo_button: None,
                worker_generation: 0,
                cancel: None,
            })),
        }
    }

    fn len(&self) -> u64 {
        self.inner.borrow().file_len
    }

    fn update_edit_actions(state: &DocumentState) {
        let dirty = state
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        let can_undo = state
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.undo_depth() > 0).unwrap_or(false));
        let can_redo = state
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.redo_depth() > 0).unwrap_or(false));
        if let Some(button) = &state.save_button {
            button.set_sensitive(dirty);
        }
        if let Some(button) = &state.undo_button {
            button.set_sensitive(can_undo);
        }
        if let Some(button) = &state.redo_button {
            button.set_sensitive(can_redo);
        }
        if let Some(label) = &state.title_label {
            let name = state
                .path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "No file open".into());
            let title = if dirty { format!("● {name}") } else { name };
            label.set_text(&title);
        }
    }

    pub fn self_test_m3(path: PathBuf) -> Result<(), String> {
        let mut document = EditableDocument::open(&path).map_err(|e| e.to_string())?;
        let original = document.read_byte(0).map_err(|e| e.to_string())?;
        let edited = (original & 0x0f) | (0x4 << 4);
        document
            .apply_edit(0, original, edited)
            .map_err(|e| e.to_string())?;
        if document.read_byte(0).map_err(|e| e.to_string())? != edited {
            return Err("overlay readback failed".into());
        }
        if !document.undo().map_err(|e| e.to_string())? {
            return Err("undo returned false".into());
        }
        if document.read_byte(0).map_err(|e| e.to_string())? != original {
            return Err("undo byte mismatch".into());
        }
        if !document.redo().map_err(|e| e.to_string())? {
            return Err("redo returned false".into());
        }
        document.save().map_err(|e| e.to_string())?;
        let saved = std::fs::read(&path).map_err(|e| e.to_string())?;
        if saved.first().copied() != Some(edited) {
            return Err("saved byte mismatch".into());
        }
        Ok(())
    }

    fn undo(&self, grid: &HexGrid) -> Result<(), String> {
        let state = self.inner.borrow_mut();
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document.undo().map_err(|e| e.to_string())?;
        }
        Self::update_edit_actions(&state);
        set_status(&state, "Undo");
        drop(state);
        grid.queue_draw();
        Ok(())
    }

    fn redo(&self, grid: &HexGrid) -> Result<(), String> {
        let state = self.inner.borrow_mut();
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document.redo().map_err(|e| e.to_string())?;
        }
        Self::update_edit_actions(&state);
        set_status(&state, "Redo");
        drop(state);
        grid.queue_draw();
        Ok(())
    }

    fn save(&self, grid: &HexGrid) -> Result<(), String> {
        let state = self.inner.borrow_mut();
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document.save().map_err(|e| e.to_string())?
        };
        Self::update_edit_actions(&state);
        set_status(
            &state,
            &format!(
                "Saved {} bytes ({} changed)",
                outcome.bytes_written, outcome.dirty_bytes
            ),
        );
        drop(state);
        grid.queue_draw();
        Ok(())
    }

    fn open_path(&self, path: PathBuf, grid: &HexGrid) -> Result<(), String> {
        let document = EditableDocument::open(&path).map_err(|e| e.to_string())?;
        let len = document.len();
        {
            let mut state = self.inner.borrow_mut();
            if let Some(cancel) = state.cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            state.document = Some(Arc::new(std::sync::Mutex::new(document)));
            state.path = Some(path.clone());
            state.file_len = len;
            state.top_row = 0;
            state.caret = 0;
            state.highlighter = None;
            state.worker_generation = state.worker_generation.wrapping_add(1);
            if let Some(adjustment) = &state.adjustment {
                adjustment.configure(0.0, 0.0, row_count(len).max(1) as f64, 1.0, 16.0, 1.0);
            }
            if let Some(label) = &state.title_label {
                label.set_text(&path.display().to_string());
            }
            set_status(
                &state,
                &format!("Opened {} ({})", path.display(), human_size(len)),
            );
        }
        grid.queue_draw();
        Ok(())
    }

    fn goto(&self, offset: u64, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.file_len == 0 {
            return;
        }
        state.caret = offset.min(state.file_len - 1);
        let row = state.caret / BYTES_PER_ROW as u64;
        let visible = page_rows(&state);
        if row < state.top_row {
            state.top_row = row;
        } else if row >= state.top_row.saturating_add(visible) {
            state.top_row = row.saturating_sub(visible.saturating_sub(1));
        }
        if let Some(adj) = &state.adjustment {
            adj.set_value(state.top_row as f64);
        }
        set_status(
            &state,
            &format!("Offset 0x{:X} ({})", state.caret, state.caret),
        );
        drop(state);
        grid.queue_draw();
    }

    fn find_next(&self, pattern: Vec<u8>, grid: &HexGrid) {
        if pattern.is_empty() {
            return;
        }
        let (document, from, generation, cancel) = {
            let mut state = self.inner.borrow_mut();
            let Some(document) = state.document.clone() else {
                set_status(&state, "Open a file before searching");
                return;
            };
            if let Some(old) = state.cancel.take() {
                old.store(true, Ordering::Relaxed);
            }
            let cancel = Arc::new(AtomicBool::new(false));
            state.cancel = Some(cancel.clone());
            state.worker_generation = state.worker_generation.wrapping_add(1);
            (
                document,
                state.caret.saturating_add(1),
                state.worker_generation,
                cancel,
            )
        };
        let weak_state = Rc::downgrade(&self.inner);
        let widget = grid.widget.clone();
        let (sender, receiver) = std::sync::mpsc::channel::<Result<Option<u64>, String>>();
        glib::timeout_add_local(std::time::Duration::from_millis(8), move || match receiver
            .try_recv()
        {
            Ok(result) => {
                let Some(inner) = weak_state.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let handle = AppState { inner };
                let mut state = handle.inner.borrow_mut();
                if generation != state.worker_generation {
                    return glib::ControlFlow::Break;
                }
                match result {
                    Ok(Some(offset)) => {
                        state.caret = offset;
                        state.highlighter = Some(offset);
                        let row = offset / BYTES_PER_ROW as u64;
                        let visible = page_rows(&state);
                        if row < state.top_row {
                            state.top_row = row;
                        } else if row >= state.top_row.saturating_add(visible) {
                            state.top_row = row.saturating_sub(visible.saturating_sub(1));
                        }
                        if let Some(adj) = &state.adjustment {
                            adj.set_value(state.top_row as f64);
                        }
                        set_status(&state, &format!("Found at 0x{offset:X} ({offset})"));
                    }
                    Ok(None) => set_status(&state, "No match after caret"),
                    Err(error) => set_status(&state, &format!("Search failed: {error}")),
                }
                drop(state);
                widget.queue_draw();
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        });
        thread::spawn(move || {
            let engine = SearchEngine::with_threads(2);
            let result = match document.lock() {
                Ok(document) => engine
                    .find_first_source(&*document, &pattern, from, &cancel)
                    .map_err(|e| e.to_string()),
                Err(_) => Err("Document lock poisoned".to_string()),
            };
            let _ = sender.send(result);
        });
    }
}

fn row_count(len: u64) -> u64 {
    len.div_ceil(BYTES_PER_ROW as u64)
}

fn page_rows(state: &DocumentState) -> u64 {
    state
        .adjustment
        .as_ref()
        .map(|a| a.page_size().max(1.0) as u64)
        .unwrap_or(1)
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn set_status(state: &DocumentState, text: &str) {
    if let Some(status) = &state.status {
        status.set_text(text);
    }
}

pub fn build_main_window_with_path(
    window: &ApplicationWindow,
    app_state: AppState,
    initial_file: Option<PathBuf>,
) -> Widget {
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.add_css_class("hexforge-root");

    let header = GtkBox::new(Orientation::Horizontal, 8);
    header.set_margin_start(10);
    header.set_margin_end(10);
    header.set_margin_top(8);
    header.set_margin_bottom(8);

    let open_button = Button::with_label("Open");
    let save_button = Button::with_label("Save");
    save_button.set_sensitive(false);
    let undo_button = Button::with_label("Undo");
    undo_button.set_sensitive(false);
    let redo_button = Button::with_label("Redo");
    redo_button.set_sensitive(false);
    let goto_entry = Entry::builder()
        .placeholder_text("Go to offset (hex, e.g. 1A2F)")
        .width_chars(24)
        .build();
    let search_entry = Entry::builder()
        .placeholder_text("Find hex bytes: 48 65 78")
        .hexpand(true)
        .build();
    let find_button = Button::with_label("Find next");
    let title_label = Label::new(Some("No file open"));
    title_label.set_halign(Align::Start);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    title_label.set_width_chars(24);

    header.append(&open_button);
    header.append(&save_button);
    header.append(&undo_button);
    header.append(&redo_button);
    header.append(&title_label);
    header.append(&goto_entry);
    header.append(&search_entry);
    header.append(&find_button);

    let content = GtkBox::new(Orientation::Horizontal, 0);
    let scrollbar = gtk::Scrollbar::new(Orientation::Vertical, None::<&gtk::Adjustment>);
    let adjustment = scrollbar.adjustment();
    scrollbar.set_vexpand(true);

    let grid = HexGrid::new(app_state.clone());
    grid.widget.set_hexpand(true);
    grid.widget.set_vexpand(true);
    grid.widget.set_focusable(true);

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Never)
        .child(&grid.widget)
        .hexpand(true)
        .vexpand(true)
        .build();
    content.append(&scroll);
    content.append(&scrollbar);

    let status = Label::new(Some("Ready — open a file to begin"));
    status.set_halign(Align::Start);
    status.set_margin_start(10);
    status.set_margin_end(10);
    status.set_margin_top(6);
    status.set_margin_bottom(6);
    status.add_css_class("dim-label");

    root.append(&header);
    root.append(&Separator::new(Orientation::Horizontal));
    root.append(&content);
    root.append(&Separator::new(Orientation::Horizontal));
    root.append(&status);

    {
        let mut state = app_state.inner.borrow_mut();
        state.adjustment = Some(adjustment.clone());
        state.status = Some(status);
        state.title_label = Some(title_label);
        state.save_button = Some(save_button.clone());
        state.undo_button = Some(undo_button.clone());
        state.redo_button = Some(redo_button.clone());
    }

    let state_for_scroll = app_state.clone();
    let grid_for_scroll = grid.clone();
    adjustment.connect_value_changed(move |adjustment| {
        state_for_scroll.inner.borrow_mut().top_row = adjustment.value().max(0.0) as u64;
        grid_for_scroll.queue_draw();
    });

    let state_for_save = app_state.clone();
    let grid_for_save = grid.clone();
    save_button.connect_clicked(move |_| {
        if let Err(error) = state_for_save.save(&grid_for_save) {
            let state = state_for_save.inner.borrow();
            set_status(&state, &format!("Save failed: {error}"));
        }
    });

    let state_for_undo = app_state.clone();
    let grid_for_undo = grid.clone();
    undo_button.connect_clicked(move |_| {
        if let Err(error) = state_for_undo.undo(&grid_for_undo) {
            let state = state_for_undo.inner.borrow();
            set_status(&state, &format!("Undo failed: {error}"));
        }
    });

    let state_for_redo = app_state.clone();
    let grid_for_redo = grid.clone();
    redo_button.connect_clicked(move |_| {
        if let Err(error) = state_for_redo.redo(&grid_for_redo) {
            let state = state_for_redo.inner.borrow();
            set_status(&state, &format!("Redo failed: {error}"));
        }
    });

    let state_for_close = app_state.clone();
    let window_for_close = window.clone();
    let grid_for_close = grid.clone();
    window.connect_close_request(move |_| {
        let dirty = state_for_close
            .inner
            .borrow()
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        if !dirty {
            return glib::Propagation::Proceed;
        }
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&window_for_close)
            .modal(true)
            .message_type(gtk::MessageType::Warning)
            .buttons(gtk::ButtonsType::None)
            .text("Unsaved changes")
            .secondary_text("Save your edits before closing?")
            .build();
        dialog.add_button("Save", gtk::ResponseType::Accept);
        dialog.add_button("Discard", gtk::ResponseType::Reject);
        dialog.add_button("Cancel", gtk::ResponseType::Cancel);
        let state = state_for_close.clone();
        let grid = grid_for_close.clone();
        let window_after_dialog = window_for_close.clone();
        dialog.connect_response(move |dialog, response| {
            match response {
                gtk::ResponseType::Accept => {
                    if state.save(&grid).is_ok() {
                        if let Some(app) = window_after_dialog.application() {
                            app.quit();
                        }
                    }
                }
                gtk::ResponseType::Reject => {
                    if let Some(app) = window_after_dialog.application() {
                        app.quit();
                    }
                }
                _ => {}
            }
            dialog.close();
        });
        dialog.present();
        glib::Propagation::Stop
    });

    let state_for_open = app_state.clone();
    let window_for_open = window.clone();
    let grid_for_open = grid.clone();
    open_button.connect_clicked(move |_| {
        let dirty = state_for_open
            .inner
            .borrow()
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        if dirty {
            let prompt = gtk::MessageDialog::builder()
                .transient_for(&window_for_open)
                .modal(true)
                .message_type(gtk::MessageType::Warning)
                .buttons(gtk::ButtonsType::None)
                .text("Unsaved changes")
                .secondary_text("Save changes before opening another file?")
                .build();
            prompt.add_button("Save", gtk::ResponseType::Accept);
            prompt.add_button("Discard", gtk::ResponseType::Reject);
            prompt.add_button("Cancel", gtk::ResponseType::Cancel);
            let state = state_for_open.clone();
            let grid = grid_for_open.clone();
            let window = window_for_open.clone();
            prompt.connect_response(move |dialog, response| {
                dialog.close();
                match response {
                    gtk::ResponseType::Accept => {
                        if state.save(&grid).is_ok() {
                            show_open_chooser(&window, state.clone(), grid.clone());
                        }
                    }
                    gtk::ResponseType::Reject => {
                        show_open_chooser(&window, state.clone(), grid.clone());
                    }
                    _ => {}
                }
            });
            prompt.present();
            return;
        }
        show_open_chooser(
            &window_for_open,
            state_for_open.clone(),
            grid_for_open.clone(),
        );
    });

    let grid_for_goto = grid.clone();
    let state_for_goto = app_state.clone();
    goto_entry.connect_activate(move |entry| {
        let raw = entry.text();
        let raw = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
        match u64::from_str_radix(raw, 16) {
            Ok(offset) if state_for_goto.len() > 0 => state_for_goto.goto(offset, &grid_for_goto),
            Ok(_) => {
                let state = state_for_goto.inner.borrow();
                set_status(&state, "Open a non-empty file first");
            }
            Err(_) => {
                let state = state_for_goto.inner.borrow();
                set_status(&state, "Invalid hex offset");
            }
        }
    });

    let grid_for_search = grid.clone();
    let state_for_search = app_state.clone();
    let entry_for_search = search_entry.clone();
    let start_search = move || match parse_hex_pattern(&entry_for_search.text()) {
        Ok(pattern) if !pattern.is_empty() => state_for_search.find_next(pattern, &grid_for_search),
        Ok(_) => {
            let state = state_for_search.inner.borrow();
            set_status(&state, "Enter at least one byte to search");
        }
        Err(error) => {
            let state = state_for_search.inner.borrow();
            set_status(&state, &error);
        }
    };
    find_button.connect_clicked(move |_| start_search());

    let grid_for_activate = grid.clone();
    let state_for_activate = app_state.clone();
    search_entry.connect_activate(move |entry| match parse_hex_pattern(&entry.text()) {
        Ok(pattern) if !pattern.is_empty() => {
            state_for_activate.find_next(pattern, &grid_for_activate)
        }
        Ok(_) => {
            let state = state_for_activate.inner.borrow();
            set_status(&state, "Enter at least one byte to search");
        }
        Err(error) => {
            let state = state_for_activate.inner.borrow();
            set_status(&state, &error);
        }
    });

    if let Some(path) = initial_file {
        if let Err(error) = app_state.open_path(path, &grid) {
            let state = app_state.inner.borrow();
            set_status(&state, &format!("Open failed: {error}"));
        }
    }

    grid.widget.grab_focus();
    root.upcast()
}

fn show_open_chooser(window: &ApplicationWindow, state: AppState, grid: HexGrid) {
    let chooser = FileChooserNative::new(
        Some("Open binary file"),
        Some(window),
        FileChooserAction::Open,
        Some("Open"),
        Some("Cancel"),
    );
    chooser.connect_response(move |chooser, response| {
        if response == ResponseType::Accept {
            if let Some(path) = chooser.file().and_then(|file| file.path()) {
                if let Err(error) = state.open_path(path, &grid) {
                    let inner = state.inner.borrow();
                    set_status(&inner, &format!("Open failed: {error}"));
                }
            }
        }
        chooser.destroy();
    });
    chooser.show();
}

fn parse_hex_pattern(text: &str) -> Result<Vec<u8>, String> {
    let compact: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect();
    if compact.is_empty() {
        return Ok(Vec::new());
    }
    if compact.len() % 2 != 0 {
        return Err("Hex patterns need pairs of digits".into());
    }
    if !compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Pattern contains a non-hex digit".into());
    }
    (0..compact.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&compact[i..i + 2], 16).map_err(|_| "Invalid hex pattern".into())
        })
        .collect()
}

#[derive(Clone)]
struct HexGrid {
    widget: HexGridWidget,
}

impl HexGrid {
    fn new(app_state: AppState) -> Self {
        let widget = imp::HexGridWidget::create(app_state);
        Self { widget }
    }

    fn queue_draw(&self) {
        self.widget.queue_draw();
    }
}

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct HexGridWidget {
        pub app_state: RefCell<Option<AppState>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for HexGridWidget {
        const NAME: &'static str = "HexForgeGrid";
        type Type = super::HexGridWidget;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Buildable,);
    }

    impl ObjectImpl for HexGridWidget {}

    impl gtk::subclass::buildable::BuildableImpl for HexGridWidget {}

    impl WidgetImpl for HexGridWidget {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            match orientation {
                gtk::Orientation::Horizontal => (980, 980, -1, -1),
                // The widget is virtual: never make its natural height depend on
                // file length. Scrolling is in row units through GtkAdjustment.
                gtk::Orientation::Vertical => (480, 480, -1, -1),
                _ => unreachable!(),
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let width = widget.width().max(1) as f32;
            let height = widget.height().max(1) as f32;
            let rect = gtk::graphene::Rect::new(0.0, 0.0, width, height);
            snapshot.push_clip(&rect);
            let bg = widget.style_context().color();
            snapshot.append_color(&bg, &rect);

            let state = self.app_state.borrow();
            if let Some(state) = state.as_ref() {
                super::snapshot_hex_grid(&widget, snapshot, state);
            }
            snapshot.pop();
        }
    }

    impl HexGridWidget {
        pub fn create(state: AppState) -> super::HexGridWidget {
            let widget: super::HexGridWidget = glib::Object::new();
            *widget.imp().app_state.borrow_mut() = Some(state.clone());
            let keys = gtk::EventControllerKey::new();
            let weak = widget.downgrade();
            keys.connect_key_pressed(move |_, key, _, mods| {
                if let Some(widget) = weak.upgrade() {
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        if super::handle_key(&state, &widget, key, mods) {
                            return glib::Propagation::Stop;
                        }
                    }
                }
                glib::Propagation::Proceed
            });
            widget.add_controller(keys);

            let click = gtk::GestureClick::new();
            let weak = widget.downgrade();
            click.connect_pressed(move |_, _, x, y| {
                if let Some(widget) = weak.upgrade() {
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        super::handle_click(&state, &widget, x as f32, y as f32);
                    }
                }
            });
            widget.add_controller(click);
            widget
        }
    }
}

glib::wrapper! {
    pub struct HexGridWidget(ObjectSubclass<imp::HexGridWidget>) @extends Widget, @implements gtk::Buildable, gtk::ConstraintTarget;
}

fn handle_click(app: &AppState, widget: &HexGridWidget, x: f32, y: f32) {
    let mut state = app.inner.borrow_mut();
    if state.file_len == 0 || y < TOP_PAD + ROW_HEIGHT {
        return;
    }
    let visible_row = ((y - TOP_PAD - ROW_HEIGHT * 2.0).max(0.0) / ROW_HEIGHT).floor() as u64;
    let row = state.top_row.saturating_add(visible_row);
    let x = x - LEFT_PAD - GUTTER_WIDTH;
    let column = if x < 16.0 * HEX_CELL_WIDTH {
        (x.max(0.0) / HEX_CELL_WIDTH).floor() as usize
    } else {
        let ascii_x = x - 16.0 * HEX_CELL_WIDTH - 18.0;
        (ascii_x.max(0.0) / ASCII_CELL_WIDTH).floor() as usize
    }
    .min(BYTES_PER_ROW - 1);
    state.caret = (row * BYTES_PER_ROW as u64 + column as u64).min(state.file_len - 1);
    set_status(
        &state,
        &format!("Offset 0x{:X} ({})", state.caret, state.caret),
    );
    drop(state);
    widget.grab_focus();
    widget.queue_draw();
}

fn snapshot_hex_grid(widget: &HexGridWidget, snapshot: &gtk::Snapshot, app: &AppState) {
    let state = app.inner.borrow();
    let width = widget.width().max(1) as f32;
    let height = widget.height().max(1) as f32;
    let visible_rows =
        ((height - TOP_PAD - ROW_HEIGHT * 2.0).max(0.0) / ROW_HEIGHT).ceil() as u64 + 1;
    let document = state.document.clone();
    let top = state.top_row;
    let file_len = state.file_len;
    let cell_color = widget.style_context().color();
    let muted = gtk::gdk::RGBA::new(0.43, 0.46, 0.52, 1.0);
    let selected_bg = gtk::gdk::RGBA::new(0.17, 0.43, 0.79, 0.92);
    let search_bg = gtk::gdk::RGBA::new(0.96, 0.72, 0.18, 0.32);
    let mut bytes = [0u8; BYTES_PER_ROW];
    let hex_layout = widget.create_pango_layout(None);
    hex_layout.set_font_description(Some(&pango::FontDescription::from_string("Monospace 10")));
    let ascii_layout = widget.create_pango_layout(None);
    ascii_layout.set_font_description(Some(&pango::FontDescription::from_string("Monospace 10")));
    let offset_layout = widget.create_pango_layout(None);
    offset_layout.set_font_description(Some(&pango::FontDescription::from_string("Monospace 10")));

    let x_hex = LEFT_PAD + GUTTER_WIDTH;
    let x_ascii = x_hex + 16.0 * HEX_CELL_WIDTH + 18.0;
    let header = "Offset     00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F     ASCII";
    offset_layout.set_text(header);
    snapshot.save();
    snapshot.translate(&gtk::graphene::Point::new(LEFT_PAD, TOP_PAD + ROW_HEIGHT));
    snapshot.append_layout(&offset_layout, &muted);
    snapshot.restore();

    for visible in 0..visible_rows {
        let row = top.saturating_add(visible);
        let offset = row.saturating_mul(BYTES_PER_ROW as u64);
        if offset >= file_len {
            break;
        }
        bytes.fill(0);
        let valid = if let Some(document) = &document {
            document
                .lock()
                .ok()
                .and_then(|d| d.read_at(offset, &mut bytes).ok())
                .unwrap_or(0)
        } else {
            0
        };
        let y = TOP_PAD + ROW_HEIGHT * (visible as f32 + 2.0);

        if let Some(found) = state.highlighter {
            if found / BYTES_PER_ROW as u64 == row {
                let col = (found % BYTES_PER_ROW as u64) as f32;
                let rect = gtk::graphene::Rect::new(
                    x_hex + col * HEX_CELL_WIDTH,
                    y - ROW_HEIGHT + 3.0,
                    HEX_CELL_WIDTH,
                    ROW_HEIGHT,
                );
                snapshot.append_color(&search_bg, &rect);
            }
        }
        let caret_row = state.caret / BYTES_PER_ROW as u64;
        let caret_col = (state.caret % BYTES_PER_ROW as u64) as usize;
        if caret_row == row {
            let nibble_x = if state.nibble_high {
                0.0
            } else {
                HEX_CELL_WIDTH / 2.0
            };
            let rect = gtk::graphene::Rect::new(
                x_hex + caret_col as f32 * HEX_CELL_WIDTH + nibble_x,
                y - ROW_HEIGHT + 3.0,
                HEX_CELL_WIDTH / 2.0,
                ROW_HEIGHT,
            );
            snapshot.append_color(&selected_bg, &rect);
        }

        offset_layout.set_text(&format!("{offset:08X}"));
        snapshot.save();
        snapshot.translate(&gtk::graphene::Point::new(LEFT_PAD, y));
        snapshot.append_layout(&offset_layout, &muted);
        snapshot.restore();

        let mut hex = String::with_capacity(BYTES_PER_ROW * 3);
        let mut ascii = String::with_capacity(BYTES_PER_ROW);
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for (i, byte) in bytes.iter().enumerate() {
            if i > 0 {
                hex.push(' ');
            }
            hex.push(HEX[(byte >> 4) as usize] as char);
            hex.push(HEX[(byte & 0x0f) as usize] as char);
            ascii.push(if i < valid && (0x20..=0x7e).contains(byte) {
                *byte as char
            } else {
                '.'
            });
        }
        hex_layout.set_text(&hex);
        ascii_layout.set_text(&ascii);

        snapshot.save();
        snapshot.translate(&gtk::graphene::Point::new(x_hex, y));
        snapshot.append_layout(&hex_layout, &cell_color);
        snapshot.restore();
        snapshot.save();
        snapshot.translate(&gtk::graphene::Point::new(x_ascii, y));
        snapshot.append_layout(&ascii_layout, &cell_color);
        snapshot.restore();
    }
    let _ = width;
}

fn handle_key(
    app: &AppState,
    widget: &HexGridWidget,
    key: Key,
    mods: gtk::gdk::ModifierType,
) -> bool {
    let mut state = app.inner.borrow_mut();
    if state.file_len == 0 {
        return false;
    }
    let file_len = state.file_len;
    let page_size = page_rows(&state);
    let byte_column = state.caret % BYTES_PER_ROW as u64;
    let row_step = 1u64;

    if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        match key {
            Key::z | Key::Z => {
                drop(state);
                let result = if mods.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
                    app.redo(&HexGrid {
                        widget: widget.clone(),
                    })
                } else {
                    app.undo(&HexGrid {
                        widget: widget.clone(),
                    })
                };
                if let Err(error) = result {
                    let state = app.inner.borrow();
                    set_status(&state, &format!("Undo/redo failed: {error}"));
                }
                return true;
            }
            Key::y | Key::Y => {
                drop(state);
                if let Err(error) = app.redo(&HexGrid {
                    widget: widget.clone(),
                }) {
                    let state = app.inner.borrow();
                    set_status(&state, &format!("Redo failed: {error}"));
                }
                return true;
            }
            _ => {}
        }
    }

    if let Some(value) = key.to_unicode().and_then(|c| c.to_digit(16)) {
        let document = state.document.clone().expect("file open implies document");
        let mut document = match document.lock() {
            Ok(document) => document,
            Err(_) => {
                set_status(&state, "Document lock poisoned");
                return true;
            }
        };
        let before = match document.read_byte(state.caret) {
            Ok(byte) => byte,
            Err(error) => {
                set_status(&state, &format!("Read failed: {error}"));
                return true;
            }
        };
        let after = if state.nibble_high {
            (before & 0x0f) | ((value as u8) << 4)
        } else {
            (before & 0xf0) | (value as u8)
        };
        let offset = state.caret;
        if let Err(error) = document.apply_edit(offset, before, after) {
            set_status(&state, &format!("Edit failed: {error}"));
            return true;
        }
        state.nibble_high = !state.nibble_high;
        if state.nibble_high {
            state.caret = state.caret.saturating_add(1).min(file_len - 1);
        }
        AppState::update_edit_actions(&state);
        set_status(
            &state,
            &format!(
                "Edited 0x{offset:X}; {} nibble",
                if state.nibble_high { "high" } else { "low" }
            ),
        );
    } else {
        match key {
            Key::Up => {
                let row = state.caret / BYTES_PER_ROW as u64;
                state.caret = row.saturating_sub(row_step) * BYTES_PER_ROW as u64 + byte_column;
            }
            Key::Down => {
                let row = state.caret / BYTES_PER_ROW as u64;
                state.caret =
                    ((row + row_step) * BYTES_PER_ROW as u64 + byte_column).min(file_len - 1);
            }
            Key::Left => {
                if !state.nibble_high {
                    state.nibble_high = true;
                } else if state.caret > 0 {
                    state.caret -= 1;
                    state.nibble_high = false;
                }
            }
            Key::Right => {
                if state.nibble_high {
                    state.nibble_high = false;
                } else {
                    state.caret = state.caret.saturating_add(1).min(file_len - 1);
                    state.nibble_high = true;
                }
            }
            Key::Page_Up => {
                state.caret = state.caret.saturating_sub(page_size * BYTES_PER_ROW as u64)
            }
            Key::Page_Down => {
                state.caret = state
                    .caret
                    .saturating_add(page_size * BYTES_PER_ROW as u64)
                    .min(file_len - 1)
            }
            Key::Home => {
                state.caret = 0;
                state.nibble_high = true;
            }
            Key::End => {
                state.caret = file_len - 1;
                state.nibble_high = false;
            }
            Key::Escape => state.highlighter = None,
            _ => return false,
        }
    }
    let row = state.caret / BYTES_PER_ROW as u64;
    if row < state.top_row {
        state.top_row = row;
    } else if row >= state.top_row.saturating_add(page_size) {
        state.top_row = row.saturating_sub(page_size.saturating_sub(1));
    }
    if let Some(adj) = &state.adjustment {
        adj.set_value(state.top_row as f64);
    }
    set_status(
        &state,
        &format!("Offset 0x{:X} / {}", state.caret, state.caret),
    );
    drop(state);
    widget.queue_draw();
    true
}
