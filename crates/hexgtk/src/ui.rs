use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use gdk::Key;
use gio::prelude::*;
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Align, ApplicationWindow, Box as GtkBox, Button, Entry, EventControllerKey, FileChooserAction,
    FileChooserNative, Label, Orientation, PolicyType, ResponseType, ScrolledWindow, Separator,
    Widget,
};
use hexcore::{ByteSource, MmapSource, RowFormatter, SearchEngine};

const BYTES_PER_ROW: usize = 16;
const ROW_HEIGHT: f64 = 20.0;
const GUTTER_WIDTH: f64 = 92.0;
const HEX_CELL_WIDTH: f64 = 25.0;
const ASCII_CELL_WIDTH: f64 = 10.0;
const LEFT_PAD: f64 = 12.0;
const TOP_PAD: f64 = 8.0;

#[derive(Clone)]
pub struct AppState {
    inner: Rc<RefCell<DocumentState>>,
}

struct DocumentState {
    source: Option<Arc<MmapSource>>,
    path: Option<PathBuf>,
    file_len: u64,
    top_row: u64,
    caret: u64,
    highlighter: Option<u64>,
    adjustment: Option<gtk::Adjustment>,
    status: Option<Label>,
    title_label: Option<Label>,
    search_entry: Option<Entry>,
    formatter: RowFormatter,
    dirty: bool,
    worker_generation: u64,
    cancel: Option<Arc<AtomicBool>>,
}

impl AppState {
    fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(DocumentState {
                source: None,
                path: None,
                file_len: 0,
                top_row: 0,
                caret: 0,
                highlighter: None,
                adjustment: None,
                status: None,
                title_label: None,
                search_entry: None,
                formatter: RowFormatter::new(BYTES_PER_ROW),
                dirty: false,
                worker_generation: 0,
                cancel: None,
            })),
        }
    }

    fn len(&self) -> u64 {
        self.inner.borrow().file_len
    }

    fn open_path(&self, path: PathBuf, grid: &HexGrid) -> Result<(), String> {
        let source = MmapSource::open(&path).map_err(|e| e.to_string())?;
        let len = source.len();
        {
            let mut state = self.inner.borrow_mut();
            if let Some(cancel) = state.cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            state.source = Some(Arc::new(source));
            state.path = Some(path.clone());
            state.file_len = len;
            state.top_row = 0;
            state.caret = 0;
            state.highlighter = None;
            state.dirty = false;
            state.worker_generation = state.worker_generation.wrapping_add(1);
            if let Some(adjustment) = &state.adjustment {
                let upper = row_count(len) as f64;
                adjustment.configure(0.0, 0.0, upper.max(1.0), 1.0, 16.0, 0.0);
            }
            if let Some(label) = &state.title_label {
                label.set_text(&path.display().to_string());
            }
            set_status(&state, &format!("Opened {} ({})", path.display(), human_size(len)));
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
        let visible = state
            .adjustment
            .as_ref()
            .map(|a| a.page_size().max(1.0) as u64)
            .unwrap_or(1);
        let top = state.top_row;
        if row < top {
            state.top_row = row;
        } else if row >= top + visible {
            state.top_row = row.saturating_sub(visible.saturating_sub(1));
        }
        if let Some(adj) = &state.adjustment {
            adj.set_value(state.top_row as f64);
        }
        grid.queue_draw();
        set_status(&state, &format!("Offset 0x{:X} ({})", state.caret, state.caret));
    }

    fn find_next(&self, pattern: Vec<u8>, grid: &HexGrid) {
        if pattern.is_empty() {
            return;
        }
        let (source, from, generation, cancel) = {
            let mut state = self.inner.borrow_mut();
            let Some(source) = state.source.clone() else {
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
                source,
                state.caret.saturating_add(1),
                state.worker_generation,
                cancel,
            )
        };

        let weak = Rc::downgrade(&self.inner);
        let grid_weak = grid.downgrade();
        thread::spawn(move || {
            let engine = SearchEngine::with_threads(2);
            let result = engine.find_first_source(source.as_ref(), &pattern, from, &cancel);
            glib::MainContext::default().invoke(move || {
                let (Some(inner), Some(grid)) = (weak.upgrade(), grid_weak.upgrade()) else {
                    return;
                };
                let state_handle = AppState { inner };
                let mut state = state_handle.inner.borrow_mut();
                if generation != state.worker_generation {
                    return;
                }
                match result {
                    Ok(Some(offset)) => {
                        state.caret = offset;
                        state.highlighter = Some(offset);
                        let row = offset / BYTES_PER_ROW as u64;
                        let visible = state
                            .adjustment
                            .as_ref()
                            .map(|a| a.page_size().max(1.0) as u64)
                            .unwrap_or(1);
                        if row < state.top_row {
                            state.top_row = row;
                        } else if row >= state.top_row + visible {
                            state.top_row = row.saturating_sub(visible.saturating_sub(1));
                        }
                        if let Some(adj) = &state.adjustment {
                            adj.set_value(state.top_row as f64);
                        }
                        set_status(&state, &format!("Found at 0x{offset:X} ({offset})"));
                    }
                    Ok(None) => set_status(&state, "No match after caret"),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                        set_status(&state, "Search cancelled")
                    }
                    Err(error) => set_status(&state, &format!("Search error: {error}")),
                }
                drop(state);
                grid.queue_draw();
            });
        });
    }
}

fn row_count(len: u64) -> u64 {
    len.div_ceil(BYTES_PER_ROW as u64)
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

pub fn build_main_window(window: &ApplicationWindow, app_state: AppState) -> Widget {
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.add_css_class("hexforge-root");

    let header = GtkBox::new(Orientation::Horizontal, 8);
    header.set_margin_start(10);
    header.set_margin_end(10);
    header.set_margin_top(8);
    header.set_margin_bottom(8);

    let open_button = Button::with_label("Open");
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
    header.append(&title_label);
    header.append(&goto_entry);
    header.append(&search_entry);
    header.append(&find_button);

    let separator = Separator::new(Orientation::Horizontal);
    let content = GtkBox::new(Orientation::Horizontal, 0);
    let scrollbar = gtk::Scrollbar::new(Orientation::Vertical, None::<&gtk::Adjustment>);
    let adjustment = scrollbar.adjustment();
    scrollbar.set_vexpand(true);

    let grid = HexGrid::new(app_state.clone());
    grid.set_hexpand(true);
    grid.set_vexpand(true);
    grid.set_focusable(true);
    grid.set_accessible_role(gtk::AccessibleRole::Grid);

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Never)
        .child(&grid)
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
    root.append(&separator);
    root.append(&content);
    root.append(&Separator::new(Orientation::Horizontal));
    root.append(&status);

    {
        let mut state = app_state.inner.borrow_mut();
        state.adjustment = Some(adjustment.clone());
        state.status = Some(status);
        state.title_label = Some(title_label);
        state.search_entry = Some(search_entry.clone());
    }

    let state_for_scroll = app_state.clone();
    let grid_for_scroll = grid.clone();
    adjustment.connect_value_changed(move |adjustment| {
        state_for_scroll.inner.borrow_mut().top_row = adjustment.value().max(0.0) as u64;
        grid_for_scroll.queue_draw();
    });

    let state_for_open = app_state.clone();
    let window_for_open = window.clone();
    let grid_for_open = grid.clone();
    open_button.connect_clicked(move |_| {
        let chooser = FileChooserNative::new(
            Some("Open binary file"),
            Some(&window_for_open),
            FileChooserAction::Open,
            Some("Open"),
            Some("Cancel"),
        );
        let state = state_for_open.clone();
        let grid = grid_for_open.clone();
        chooser.connect_response(move |chooser, response| {
            if response == ResponseType::Accept {
                if let Some(file) = chooser.file() {
                    if let Some(path) = file.path() {
                        if let Err(error) = state.open_path(path, &grid) {
                            let mut inner = state.inner.borrow_mut();
                            set_status(&inner, &format!("Open failed: {error}"));
                        }
                    }
                }
            }
            chooser.destroy();
        });
        chooser.show();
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
    let search_for_search = search_entry.clone();
    let start_search = move || {
        match parse_hex_pattern(&search_for_search.text()) {
            Ok(pattern) if !pattern.is_empty() => state_for_search.find_next(pattern, &grid_for_search),
            Ok(_) => {
                let state = state_for_search.inner.borrow();
                set_status(&state, "Enter at least one byte to search");
            }
            Err(error) => {
                let state = state_for_search.inner.borrow();
                set_status(&state, &error);
            }
        }
    };
    find_button.connect_clicked(move |_| start_search());
    search_entry.connect_activate(move |_| {
        let Ok(pattern) = parse_hex_pattern(&search_entry.text()) else {
            return;
        };
        app_state.find_next(pattern, &grid);
    });

    content.set_focus_child(Some(&grid));
    grid.grab_focus();
    root.upcast()
}

fn parse_hex_pattern(text: &str) -> Result<Vec<u8>, String> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace() && *c != '_').collect();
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
        .map(|i| u8::from_str_radix(&compact[i..i + 2], 16).map_err(|_| "Invalid hex pattern".into()))
        .collect()
}

#[derive(Clone)]
struct HexGrid {
    area: gtk::DrawingArea,
    app_state: AppState,
    top_row: Rc<Cell<u64>>,
}

impl HexGrid {
    fn new(app_state: AppState) -> Self {
        let top_row = Rc::new(Cell::new(0));
        let area = gtk::DrawingArea::new();
        area.set_content_width(1000);
        area.set_content_height(600);
        area.set_focusable(true);
        area.set_can_target(true);

        let state = app_state.clone();
        let top = top_row.clone();
        area.set_draw_func(move |area, cr, width, height| {
            draw_hex_grid(area, cr, width, height, &state, top.get());
        });

        let pointer = gtk::GestureClick::new();
        let state = app_state.clone();
        let top = top_row.clone();
        pointer.connect_pressed(move |_, _, x, y| {
            if let Some(inner) = state.inner.try_borrow_mut().ok() {
                let row = top.get() + ((y - TOP_PAD).max(0.0) / ROW_HEIGHT).floor() as u64;
                let x = x - LEFT_PAD - GUTTER_WIDTH;
                let byte_index = if x < 16.0 * HEX_CELL_WIDTH {
                    (x / HEX_CELL_WIDTH / 3.0).floor() as usize
                } else {
                    let ascii_x = x - 16.0 * HEX_CELL_WIDTH - 18.0;
                    (ascii_x / ASCII_CELL_WIDTH).floor() as usize
                };
                let offset = row * BYTES_PER_ROW as u64 + byte_index.min(BYTES_PER_ROW - 1) as u64;
                if inner.file_len > 0 {
                    drop(inner);
                    state.goto(offset, &state_grid_placeholder());
                }
            }
        });
        area.add_controller(pointer);

        let keys = EventControllerKey::new();
        let state = app_state.clone();
        let area_for_keys = area.clone();
        keys.connect_key_pressed(move |_, key, _, mods| {
            let handled = handle_key(&state, &area_for_keys, key, mods);
            if handled {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        area.add_controller(keys);

        Self {
            area,
            app_state,
            top_row,
        }
    }

    fn queue_draw(&self) {
        self.area.queue_draw();
    }

    fn set_hexpand(&self, yes: bool) {
        self.area.set_hexpand(yes);
    }

    fn set_vexpand(&self, yes: bool) {
        self.area.set_vexpand(yes);
    }

    fn set_focusable(&self, yes: bool) {
        self.area.set_focusable(yes);
    }

    fn grab_focus(&self) {
        self.area.grab_focus();
    }

    fn downgrade(&self) -> glib::WeakRef<HexGrid> {
        // A lightweight wrapper cannot be weak-ref'ed as a GTK object; retain a weak
        // DrawingArea and rebuild a wrapper after the asynchronous operation.
        self.area.downgrade()
    }
}

// Draw callback keeps the GtkDrawingArea surface virtual: only visible rows are
// read, formatted, and painted. No per-byte Gtk widgets are created.
fn draw_hex_grid(
    area: &gtk::DrawingArea,
    cr: &gtk::cairo::Context,
    width: i32,
    height: i32,
    app: &AppState,
    top_row_cache: u64,
) {
    let Ok(mut state) = app.inner.try_borrow_mut() else {
        return;
    };
    let width_f = width as f64;
    let height_f = height as f64;
    let style = area.style_context();
    let bg = style.color();
    cr.set_source_rgba(bg.red() as f64, bg.green() as f64, bg.blue() as f64, 1.0);
    let _ = cr.paint();

    let path_label = state
        .path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "No file open".into());
    cr.select_font_face("Monospace", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Normal);
    cr.set_font_size(13.0);
    let file_len = state.file_len;
    let top = state.top_row.max(top_row_cache);
    let visible_rows = ((height_f - TOP_PAD).max(0.0) / ROW_HEIGHT).ceil() as u64 + 1;
    let source = state.source.clone();

    // Fixed header row.
    cr.set_source_rgb(0.45, 0.48, 0.54);
    cr.move_to(LEFT_PAD, TOP_PAD + ROW_HEIGHT);
    let _ = cr.show_text("Offset     00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F     ASCII");
    cr.set_source_rgb(0.08, 0.10, 0.13);

    let mut bytes = [0u8; BYTES_PER_ROW];
    for visible in 0..visible_rows {
        let row = top + visible;
        let offset = row * BYTES_PER_ROW as u64;
        if offset >= file_len {
            break;
        }
        bytes.fill(0);
        if let Some(source) = &source {
            let got = source.read_at(offset, &mut bytes).unwrap_or(0);
            if got < bytes.len() {
                bytes[got..].fill(0);
            }
        }

        let y = TOP_PAD + ROW_HEIGHT * (visible as f64 + 2.0);
        let row_label = format!("{offset:08X}");
        cr.set_source_rgb(0.48, 0.51, 0.58);
        cr.move_to(LEFT_PAD, y);
        let _ = cr.show_text(&row_label);

        let mut hex = [0u8; BYTES_PER_ROW * 3];
        let mut ascii = [b' '; BYTES_PER_ROW];
        for (i, byte) in bytes.iter().enumerate() {
            let digits = format!("{byte:02X}");
            hex[i * 3] = digits.as_bytes()[0];
            hex[i * 3 + 1] = digits.as_bytes()[1];
            hex[i * 3 + 2] = b' ';
            ascii[i] = if (0x20..=0x7e).contains(byte) { *byte } else { b'.' };
        }

        if let Some(found) = state.highlighter {
            if found / BYTES_PER_ROW as u64 == row {
                let col = (found % BYTES_PER_ROW as u64) as f64;
                cr.set_source_rgba(0.96, 0.73, 0.21, 0.23);
                cr.rectangle(
                    LEFT_PAD + GUTTER_WIDTH + col * HEX_CELL_WIDTH,
                    y - ROW_HEIGHT + 3.0,
                    HEX_CELL_WIDTH,
                    ROW_HEIGHT,
                );
                let _ = cr.fill();
            }
        }
        cr.set_source_rgb(0.09, 0.11, 0.14);
        cr.move_to(LEFT_PAD + GUTTER_WIDTH, y);
        let _ = cr.show_text(std::str::from_utf8(&hex).unwrap_or(""));
        cr.move_to(LEFT_PAD + GUTTER_WIDTH + 16.0 * HEX_CELL_WIDTH + 18.0, y);
        let _ = cr.show_text(std::str::from_utf8(&ascii).unwrap_or(""));

        let caret_row = state.caret / BYTES_PER_ROW as u64;
        if caret_row == row {
            let col = (state.caret % BYTES_PER_ROW as u64) as f64;
            cr.set_source_rgb(0.13, 0.43, 0.82);
            cr.rectangle(
                LEFT_PAD + GUTTER_WIDTH + col * HEX_CELL_WIDTH,
                y - ROW_HEIGHT + 3.0,
                HEX_CELL_WIDTH,
                ROW_HEIGHT,
            );
            let _ = cr.fill();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            let hi = bytes[col as usize] >> 4;
            let lo = bytes[col as usize] & 0x0f;
            let glyphs = b"0123456789ABCDEF";
            let digit = [glyphs[hi as usize], glyphs[lo as usize]];
            cr.move_to(LEFT_PAD + GUTTER_WIDTH + col * HEX_CELL_WIDTH + 2.0, y);
            let _ = cr.show_text(std::str::from_utf8(&digit).unwrap_or(""));
        }
    }

    // The full path is kept in the document state for title/status and tooltips.
    let _ = (path_label, width_f);
}

fn handle_key(app: &AppState, area: &gtk::DrawingArea, key: Key, mods: gtk::gdk::ModifierType) -> bool {
    let mut state = app.inner.borrow_mut();
    if state.file_len == 0 {
        return false;
    }
    let file_len = state.file_len;
    let page_size = state
        .adjustment
        .as_ref()
        .map(|a| a.page_size().max(1.0) as u64)
        .unwrap_or(20);
    let row_delta = if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        BYTES_PER_ROW as u64
    } else {
        1
    };
    match key {
        Key::Up => state.caret = state.caret.saturating_sub(row_delta),
        Key::Down => state.caret = state.caret.saturating_add(row_delta).min(file_len - 1),
        Key::Left => state.caret = state.caret.saturating_sub(1),
        Key::Right => state.caret = state.caret.saturating_add(1).min(file_len - 1),
        Key::Page_Up => {
            state.caret = state.caret.saturating_sub(page_size * BYTES_PER_ROW as u64)
        }
        Key::Page_Down => {
            state.caret = state
                .caret
                .saturating_add(page_size * BYTES_PER_ROW as u64)
                .min(file_len - 1)
        }
        Key::Home => state.caret = 0,
        Key::End => state.caret = file_len - 1,
        Key::Escape => state.highlighter = None,
        _ => return false,
    }
    let row = state.caret / BYTES_PER_ROW as u64;
    if row < state.top_row {
        state.top_row = row;
    } else if row >= state.top_row + page_size {
        state.top_row = row.saturating_sub(page_size.saturating_sub(1));
    }
    if let Some(adj) = &state.adjustment {
        adj.set_value(state.top_row as f64);
    }
    set_status(&state, &format!("Offset 0x{:X} / {}", state.caret, state.caret));
    drop(state);
    area.queue_draw();
    true
}

fn state_grid_placeholder() -> HexGrid {
    panic!("placeholder: pointer action should be wired with grid model")
}
