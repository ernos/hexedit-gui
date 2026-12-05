use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use gdk::Key;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{
    Align, ApplicationWindow, Box as GtkBox, Button, Entry, FileChooserAction, FileChooserNative,
    Label, Orientation, PolicyType, ResponseType, ScrolledWindow, Separator, Widget,
};
use hexcore::{ByteSource, EditableDocument, SearchEngine};

 use crate::plugin;
use crate::plugin::{PluginAnnotation, PluginCommandContext, PluginHandle, PluginInvocationResult, PluginManager, PluginSettings};

const BYTES_PER_ROW: usize = 16;
const ROW_HEIGHT: f32 = 20.0;
const GUTTER_WIDTH: f32 = 92.0;
const ASCII_GAP: f32 = 18.0;
const LEFT_PAD: f32 = 12.0;
const TOP_PAD: f32 = 8.0;
const MONO_FONT: &str = "Monospace 10";
const SEARCH_RESULT_CAP: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
struct AppSettings {
    backup_on_save: bool,
    edit_mode_by_default: bool,
    disabled_plugins: Vec<String>,
    window_width: i32,
    window_height: i32,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            backup_on_save: false,
            edit_mode_by_default: false,
            disabled_plugins: Vec::new(),
            window_width: 1180,
            window_height: 760,
        }
    }
}

impl AppSettings {
    fn config_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
        base.map(|b| b.join("hexforge").join("settings.conf"))
    }

    fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut settings = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let raw = value.trim();
            match key {
                "backup_on_save" => settings.backup_on_save = matches!(raw, "1" | "true" | "yes" | "on"),
                "edit_mode_by_default" => settings.edit_mode_by_default = matches!(raw, "1" | "true" | "yes" | "on"),
                "disabled_plugins" => {
                    settings.disabled_plugins = raw
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    settings.disabled_plugins.sort();
                    settings.disabled_plugins.dedup();
                }
                "window_width" => {
                    if let Ok(v) = raw.parse::<i32>() { settings.window_width = v; }
                }
                "window_height" => {
                    if let Ok(v) = raw.parse::<i32>() { settings.window_height = v; }
                }
                _ => {}
            }
        }
        settings
    }

    fn save(&self) -> Result<(), String> {
        let Some(path) = Self::config_path() else {
            return Err("Cannot determine config directory".into());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let text = format!(
            "backup_on_save={}\nedit_mode_by_default={}\ndisabled_plugins={}\nwindow_width={}\nwindow_height={}\n",
            self.backup_on_save,
            self.edit_mode_by_default,
            self.disabled_plugins.join(","),
            self.window_width,
            self.window_height,
        );
        std::fs::write(path, text).map_err(|e| e.to_string())
    }
}

const KEYBINDINGS: &[(&str, &str)] = &[
    ("Ctrl+O", "Open file"),
    ("Ctrl+S", "Save"),
    ("Ctrl+Z", "Undo"),
    ("Ctrl+Y / Ctrl+Shift+Z", "Redo"),
    ("Ctrl+F", "Find"),
    ("F3 / Shift+F3", "Next / previous search result"),
    ("Count button/menu", "Count all matches (bounded list)"),
    ("Ctrl+G", "Go to offset"),
    ("Ctrl+C", "Copy selection as hex"),
    ("Ctrl+V", "Paste hex bytes (overwrite)"),
    ("Ctrl+A", "Select all"),
    ("Ctrl+B", "Toggle bookmark at caret"),
    ("F2 / Shift+F2", "Next / previous bookmark"),
    ("Arrows / PageUp / PageDown / Home / End", "Move caret"),
    ("Shift + navigation/click", "Extend selection"),
    ("Esc", "Clear selection/highlight"),
    ("Hex digits (Edit Mode, hex pane)", "Overwrite nibble"),
    ("Printable ASCII (Edit Mode, ASCII pane)", "Overwrite byte"),
    ("; (semicolon)", "Add/edit comment at caret (when Comments plugin enabled)"),
];

#[derive(Clone, Debug, Eq, PartialEq)]
enum SearchPattern {
    Bytes(Vec<Option<u8>>),
    Ascii(Vec<u8>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchMode {
    Hex,
    Text,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaretPane {
    Hex,
    Ascii,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchDirection {
    Forward,
    Backward,
}

enum SearchCompletion {
    Found { offset: u64, wrapped: bool },
    NotFound,
    Count(hexcore::FindAll),
}

#[derive(Clone)]
pub struct AppState {
    inner: Rc<RefCell<DocumentState>>,
}

struct DocumentState {
    document: Option<Arc<std::sync::Mutex<EditableDocument>>>,
    path: Option<PathBuf>,
    file_len: u64,
    top_row: u64,
    visible_rows: u64,
    caret: u64,
    nibble_high: bool,
    caret_pane: CaretPane,
    selection_anchor: Option<u64>,
    highlighter: Option<u64>,
    adjustment: Option<gtk::Adjustment>,
    status: Option<Label>,
    title_label: Option<Label>,
    save_button: Option<Button>,
    undo_button: Option<Button>,
    redo_button: Option<Button>,
    cancel_button: Option<Button>,
    wrap_check: Option<gtk::CheckButton>,
    search_entry: Option<Entry>,
    search_mode_combo: Option<gtk::ComboBoxText>,
    history_combo: Option<gtk::ComboBoxText>,
    edit_mode_check: Option<gtk::CheckButton>,
    edit_mode: bool,
    settings: AppSettings,
    search_history: Vec<String>,
    search_results: Vec<u64>,
    search_result_index: usize,
    search_results_query: Option<String>,
    search_result_label: Option<Label>,
    bookmarks: Vec<u64>,
    inspector_label: Option<Label>,
    bookmarks_label: Option<Label>,
    plugin_manager: PluginManager,
    plugin_annotations: std::collections::BTreeMap<u64, String>,
    plugin_inspector_fields: Vec<plugin::InspectorField>,
    plugin_annotation_generation: u64,
    plugin_inspector_generation: u64,
    worker_generation: u64,
    cancel: Option<Arc<AtomicBool>>,
}

impl AppState {
    pub fn new() -> Self {
        let settings = AppSettings::load();
        let edit_mode = settings.edit_mode_by_default;
        let plugin_settings = PluginSettings {
            disabled: settings.disabled_plugins.clone(),
        };
        let plugin_manager = PluginManager::discover(&plugin_settings);
        Self {
            inner: Rc::new(RefCell::new(DocumentState {
                document: None,
                path: None,
                file_len: 0,
                top_row: 0,
                visible_rows: 16,
                caret: 0,
                nibble_high: true,
                caret_pane: CaretPane::Hex,
                selection_anchor: None,
                highlighter: None,
                adjustment: None,
                status: None,
                title_label: None,
                save_button: None,
                undo_button: None,
                redo_button: None,
                cancel_button: None,
                wrap_check: None,
                search_entry: None,
                search_mode_combo: None,
                history_combo: None,
                edit_mode_check: None,
                edit_mode,
                settings,
                search_history: Vec::new(),
                search_results: Vec::new(),
                search_result_index: 0,
                search_results_query: None,
                search_result_label: None,
                bookmarks: Vec::new(),
                inspector_label: None,
                bookmarks_label: None,
                plugin_manager,
                plugin_annotations: std::collections::BTreeMap::new(),
                plugin_inspector_fields: Vec::new(),
                plugin_annotation_generation: 0,
                plugin_inspector_generation: 0,
                worker_generation: 0,
                cancel: None,
            })),
        }
    }

    pub fn window_size(&self) -> (i32, i32) {
        let s = self.inner.borrow();
        (s.settings.window_width.clamp(600, 8000), s.settings.window_height.clamp(400, 8000))
    }

    pub fn save_window_size(&self, width: i32, height: i32) {
        if width < 200 || height < 200 {
            return;
        }
        let mut s = self.inner.borrow_mut();
        if s.settings.window_width == width && s.settings.window_height == height {
            return;
        }
        s.settings.window_width = width;
        s.settings.window_height = height;
        let _ = s.settings.save();
    }

    fn len(&self) -> u64 {
        self.inner.borrow().file_len
    }

    fn update_edit_actions(state: &DocumentState) {
        let dirty = state
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        let can_undo = state.edit_mode
            && state
                .document
                .as_ref()
                .is_some_and(|doc| doc.lock().map(|d| d.undo_depth() > 0).unwrap_or(false));
        let can_redo = state.edit_mode
            && state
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
            let mode = if state.edit_mode { "Edit" } else { "View" };
            let title = if dirty {
                format!("● [{mode}] {name}")
            } else {
                format!("[{mode}] {name}")
            };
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
        if !state.edit_mode {
            set_status(&state, "View mode: enable Edit Mode to undo");
            return Ok(());
        }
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
        self.refresh_inspector();
        Ok(())
    }

    fn redo(&self, grid: &HexGrid) -> Result<(), String> {
        let state = self.inner.borrow_mut();
        if !state.edit_mode {
            set_status(&state, "View mode: enable Edit Mode to redo");
            return Ok(());
        }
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
        self.refresh_inspector();
        Ok(())
    }

    fn save(&self, grid: &HexGrid) -> Result<(), String> {
        let state = self.inner.borrow_mut();
        let document = state
            .document
            .clone()
            .ok_or_else(|| "No document open".to_string())?;
        let backup_on_save = state.settings.backup_on_save;
        let path = state.path.clone();
        if backup_on_save {
            let Some(path) = path.as_ref() else {
                return Err("No file path for backup".into());
            };
            let backup_path = PathBuf::from(format!("{}.bak", path.display()));
            std::fs::copy(path, &backup_path).map_err(|e| {
                format!("Backup to {} failed: {e}", backup_path.display())
            })?;
        }
        let outcome = {
            let mut document = document
                .lock()
                .map_err(|_| "Document lock poisoned".to_string())?;
            document.save().map_err(|e| e.to_string())?
        };
        Self::update_edit_actions(&state);
        let backup_note = if backup_on_save { " (backup .bak created)" } else { "" };
        set_status(
            &state,
            &format!(
                "Saved {} bytes ({} changed){}",
                outcome.bytes_written, outcome.dirty_bytes, backup_note
            ),
        );
        drop(state);
        grid.queue_draw();
        self.refresh_inspector();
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
            state.search_results.clear();
            state.search_result_index = 0;
            state.search_results_query = None;
            state.bookmarks.clear();
            state.plugin_annotations.clear();
            state.plugin_inspector_fields.clear();
            state.worker_generation = state.worker_generation.wrapping_add(1);
            if let Some(adjustment) = &state.adjustment {
                let page = state.visible_rows.max(1) as f64;
                adjustment.configure(0.0, 0.0, row_count(len).max(1) as f64, 1.0, page, page);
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
        self.refresh_inspector();
        self.refresh_result_label();
        self.refresh_plugin_annotations(grid);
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
        self.refresh_inspector();
        self.refresh_plugin_annotations(grid);
    }

    fn cancel_search(&self) {
        let mut state = self.inner.borrow_mut();
        if let Some(cancel) = state.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
            if let Some(button) = &state.cancel_button {
                button.set_sensitive(false);
            }
            set_status(&state, "Cancellation requested…");
        }
    }

    fn search(
        &self,
        pattern: SearchPattern,
        grid: &HexGrid,
        direction: SearchDirection,
        wrap: bool,
        count_all: bool,
    ) {
        let needle_len = match &pattern {
            SearchPattern::Bytes(bytes) => bytes.len(),
            SearchPattern::Ascii(bytes) => bytes.len(),
        };
        if needle_len == 0 {
            return;
        }
        let (document, caret, generation, cancel) = {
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
            if let Some(button) = &state.cancel_button {
                button.set_sensitive(true);
            }
            let total = state.file_len;
            set_status(&state, &format!("Searching 0 / {total} bytes…"));
            (document, state.caret, state.worker_generation, cancel)
        };
        let weak_state = Rc::downgrade(&self.inner);
        let widget = grid.widget.clone();
        let (sender, receiver) = std::sync::mpsc::channel::<SearchProgress>();
        let receiver_cancel = cancel.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(40), move || match receiver
            .try_recv()
        {
            Ok(SearchProgress::Progress(done, total)) => {
                if let Some(inner) = weak_state.upgrade() {
                    let state = inner.borrow();
                    if let Some(status) = &state.status {
                        status.set_text(&format!("Searching {done} / {total} bytes…"));
                    }
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            }
            Ok(SearchProgress::Finished(result)) => {
                if let Some(inner) = weak_state.upgrade() {
                    let handle = AppState { inner };
                    let mut state = handle.inner.borrow_mut();
                    if generation != state.worker_generation {
                        return glib::ControlFlow::Break;
                    }
                    if let Some(button) = &state.cancel_button {
                        button.set_sensitive(false);
                    }
                    state.cancel = None;
                    match result {
                        Ok(SearchCompletion::Found { offset, wrapped }) => {
                            state.caret = offset;
                            state.nibble_high = true;
                            state.highlighter = Some(offset);
                            reveal_offset(&mut state, offset);
                            set_status(
                                &state,
                                &format!(
                                    "Found 0x{:X}{}",
                                    offset,
                                    if wrapped { " (wrapped)" } else { "" }
                                ),
                            );
                        }
                        Ok(SearchCompletion::NotFound) => set_status(&state, "No match"),
                        Ok(SearchCompletion::Count(result)) => {
                            let suffix = if result.truncated {
                                format!(" (first {} shown)", result.hits.len())
                            } else {
                                String::new()
                            };
                            let total = result.hits.len();
                            let shown = if result.count == 0 {
                                "0/0".to_string()
                            } else {
                                format!("1/{total}")
                            };
                            set_status(
                                &state,
                                &format!("{} matches{}{}", result.count, suffix, if total > 0 { " — use Next/Prev to navigate results" } else { "" }),
                            );
                            state.search_results = result.hits.clone();
                            state.search_result_index = 0;
                            state.highlighter = result.hits.first().copied();
                            if let Some(offset) = result.hits.first().copied() {
                                reveal_offset(&mut state, offset);
                            }
                            if let Some(label) = &state.search_result_label {
                                label.set_text(&shown);
                            }
                        }
                        Err(error) if error.contains("cancelled") => {
                            set_status(&state, "Search cancelled")
                        }
                        Err(error) => set_status(&state, &format!("Search error: {error}")),
                    }
                    drop(state);
                    widget.queue_draw();
                    handle.refresh_inspector();
                }
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if receiver_cancel.load(Ordering::Relaxed) {
                    if let Some(inner) = weak_state.upgrade() {
                        let state = inner.borrow();
                        set_status(&state, "Cancelling search…");
                    }
                }
                glib::ControlFlow::Continue
            }
        });
        let progress_sender = sender.clone();
        thread::spawn(move || {
            let result = run_search(
                SearchRequest {
                    document,
                    pattern,
                    caret,
                    direction,
                    wrap,
                    count_all,
                },
                cancel,
                progress_sender,
            );
            let _ = sender.send(SearchProgress::Finished(result));
        });
    }

    fn count_matches(&self, pattern: SearchPattern, query: &str, grid: &HexGrid) {
        self.remember_search(query);
        {
            let mut state = self.inner.borrow_mut();
            state.search_results.clear();
            state.search_result_index = 0;
            state.search_results_query = Some(query.trim().to_string());
        }
        self.refresh_result_label();
        self.search(pattern, grid, SearchDirection::Forward, false, true);
    }

    fn remember_search(&self, query: &str) {
        let mut state = self.inner.borrow_mut();
        let q = query.trim().to_string();
        if q.is_empty() {
            return;
        }
        state.search_history.retain(|entry| entry != &q);
        state.search_history.insert(0, q);
        state.search_history.truncate(20);
        if let Some(combo) = &state.history_combo {
            combo.remove_all();
            for entry in &state.search_history {
                combo.append_text(entry);
            }
            combo.set_active(Some(0));
        }
    }
}

enum SearchProgress {
    Progress(u64, u64),
    Finished(Result<SearchCompletion, String>),
}

fn reveal_offset(state: &mut DocumentState, offset: u64) {
    state.caret = offset.min(state.file_len.saturating_sub(1));
    let row = state.caret / BYTES_PER_ROW as u64;
    let visible = page_rows(state);
    if row < state.top_row {
        state.top_row = row;
    } else if row >= state.top_row.saturating_add(visible) {
        state.top_row = row.saturating_sub(visible.saturating_sub(1));
    }
    if let Some(adjustment) = &state.adjustment {
        adjustment.set_value(state.top_row as f64);
    }
}

/// Wire the vertical adjustment to the grid's top row.
///
/// `Adjustment::set_value` runs `value-changed` handlers synchronously, and the
/// key/goto/reveal paths call it while `AppState::inner` is already mutably
/// borrowed. Re-borrowing there panics inside the GTK signal trampoline (GTK
/// callbacks cannot unwind, so the process aborts). Those call sites have
/// already stored the new `top_row` themselves, so the handler only has to pick
/// up values set by the user dragging the scrollbar and may skip while borrowed.
fn connect_scroll_adjustment(state: &AppState, adjustment: &gtk::Adjustment, grid: &HexGrid) {
    let inner = state.inner.clone();
    let app = state.clone();
    let widget = grid.widget.clone();
    let grid_clone = grid.clone();
    adjustment.connect_value_changed(move |adjustment| {
        let changed = if let Ok(mut state) = inner.try_borrow_mut() {
            let new_top = adjustment.value().max(0.0) as u64;
            let changed = state.top_row != new_top;
            state.top_row = new_top;
            changed
        } else {
            false
        };
        widget.queue_draw();
        if changed {
            app.refresh_plugin_annotations(&grid_clone);
        }
    });
}

fn pattern_matches(data: &[u8], at: usize, pattern: &SearchPattern) -> bool {
    match pattern {
        SearchPattern::Ascii(bytes) => data
            .get(at..at.saturating_add(bytes.len()))
            .is_some_and(|slice| slice == bytes),
        SearchPattern::Bytes(bytes) => {
            data.get(at..at.saturating_add(bytes.len()))
                .is_some_and(|slice| {
                    bytes
                        .iter()
                        .zip(slice)
                        .all(|(expected, actual)| expected.is_none_or(|b| b == *actual))
                })
        }
    }
}

fn scan_pattern(
    document: &dyn ByteSource,
    pattern: &SearchPattern,
    from: u64,
    to: u64,
    direction: SearchDirection,
    cancel: &AtomicBool,
    progress: &std::sync::mpsc::Sender<SearchProgress>,
) -> Result<Option<u64>, String> {
    let len = document.len();
    if pattern.is_empty() || from >= to || to > len {
        return Ok(None);
    }
    let needle_len = pattern.len() as u64;
    if to.saturating_sub(from) < needle_len {
        return Ok(None);
    }
    const CHUNK: u64 = 1024 * 1024;
    match direction {
        SearchDirection::Forward => {
            let mut start = from;
            while start + needle_len <= to {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let end = (start + CHUNK + needle_len - 1).min(to);
                let mut bytes = vec![0u8; (end - start) as usize];
                let n = document
                    .read_at(start, &mut bytes)
                    .map_err(|e| e.to_string())?;
                bytes.truncate(n);
                if bytes.len() < needle_len as usize {
                    return Ok(None);
                }
                let last_start = bytes.len() - needle_len as usize;
                for i in 0..=last_start {
                    if pattern_matches(&bytes, i, pattern) {
                        return Ok(Some(start + i as u64));
                    }
                }
                let advance = (end - start).saturating_sub(needle_len - 1).max(1);
                start += advance;
                let _ = progress.send(SearchProgress::Progress(
                    start.saturating_sub(from).min(to - from),
                    to - from,
                ));
            }
        }
        SearchDirection::Backward => {
            let mut end = to;
            while end > from + needle_len - 1 {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let start = end.saturating_sub(CHUNK + needle_len - 1).max(from);
                let mut bytes = vec![0u8; (end - start) as usize];
                let n = document
                    .read_at(start, &mut bytes)
                    .map_err(|e| e.to_string())?;
                bytes.truncate(n);
                if bytes.len() >= needle_len as usize {
                    let mut i = (bytes.len() - needle_len as usize) as isize;
                    while i >= 0 {
                        if pattern_matches(&bytes, i as usize, pattern) {
                            return Ok(Some(start + i as u64));
                        }
                        i -= 1;
                    }
                }
                let advance = end
                    .saturating_sub(start)
                    .saturating_sub(needle_len - 1)
                    .max(1);
                end -= advance;
                let _ = progress.send(SearchProgress::Progress(
                    to.saturating_sub(end).min(to - from),
                    to - from,
                ));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
fn locate_pattern_in_bytes(
    data: &[u8],
    pattern: &SearchPattern,
    caret: usize,
    direction: SearchDirection,
    wrap: bool,
) -> Option<(usize, bool)> {
    match direction {
        SearchDirection::Forward => {
            let start = caret.saturating_add(1);
            if start <= data.len() {
                if let Some(offset) =
                    (start..data.len()).find(|&at| pattern_matches(data, at, pattern))
                {
                    return Some((offset, false));
                }
            }
            if wrap {
                (0..=caret.min(data.len()))
                    .find(|&at| pattern_matches(data, at, pattern))
                    .map(|at| (at, true))
            } else {
                None
            }
        }
        SearchDirection::Backward => {
            let start = caret.min(data.len());
            if start > 0 {
                if let Some(offset) = (0..start)
                    .rev()
                    .find(|&at| pattern_matches(data, at, pattern))
                {
                    return Some((offset, false));
                }
            }
            if wrap {
                (start..data.len())
                    .rev()
                    .find(|&at| pattern_matches(data, at, pattern))
                    .map(|at| (at, true))
            } else {
                None
            }
        }
    }
}

struct SearchRequest {
    document: Arc<std::sync::Mutex<EditableDocument>>,
    pattern: SearchPattern,
    caret: u64,
    direction: SearchDirection,
    wrap: bool,
    count_all: bool,
}

fn run_search(
    request: SearchRequest,
    cancel: Arc<AtomicBool>,
    progress: std::sync::mpsc::Sender<SearchProgress>,
) -> Result<SearchCompletion, String> {
    let SearchRequest {
        document,
        pattern,
        caret,
        direction,
        wrap,
        count_all,
    } = request;
    let document = document
        .lock()
        .map_err(|_| "document lock poisoned".to_string())?;
    let len = document.len();
    if len == 0 {
        return Ok(SearchCompletion::NotFound);
    }
    if count_all
        && matches!(pattern, SearchPattern::Bytes(ref parts) if parts.iter().all(Option::is_some))
    {
        if let SearchPattern::Bytes(parts) = &pattern {
            let literal: Vec<u8> = parts.iter().map(|b| b.unwrap()).collect();
            let progress_sender = progress.clone();
            let result = SearchEngine::with_threads(2)
                .count_all_document(
                    &*document,
                    &literal,
                    0,
                    SEARCH_RESULT_CAP,
                    &cancel,
                    move |done, total| {
                        let _ = progress_sender.send(SearchProgress::Progress(done, total));
                    },
                )
                .map_err(|e| e.to_string())?;
            return Ok(SearchCompletion::Count(result));
        }
    }
    if count_all {
        let mut result = hexcore::FindAll {
            hits: Vec::new(),
            count: 0,
            truncated: false,
            bytes_scanned: 0,
            elapsed_ns: 0,
            progress_bytes: 0,
            cancelled: false,
        };
        let mut offset = 0u64;
        while offset < len {
            if cancel.load(Ordering::Relaxed) {
                result.cancelled = true;
                break;
            }
            let end = (offset + 1024 * 1024).min(len);
            let mut bytes = vec![0u8; (end - offset) as usize];
            let n = document
                .read_at(offset, &mut bytes)
                .map_err(|e| e.to_string())?;
            bytes.truncate(n);
            for i in 0..bytes.len() {
                if pattern_matches(&bytes, i, &pattern) {
                    result.count += 1;
                    if result.hits.len() < SEARCH_RESULT_CAP {
                        result.hits.push(offset + i as u64);
                    } else {
                        result.truncated = true;
                    }
                }
            }
            offset = end;
            result.progress_bytes = offset;
            let _ = progress.send(SearchProgress::Progress(offset, len));
        }
        result.bytes_scanned = result.progress_bytes;
        return Ok(SearchCompletion::Count(result));
    }
    let start = match direction {
        SearchDirection::Forward => caret.saturating_add(1),
        SearchDirection::Backward => caret.min(len),
    };
    let end = match direction {
        SearchDirection::Forward => len,
        SearchDirection::Backward => caret.min(len),
    };
    if let Some(offset) = scan_pattern(
        &*document, &pattern, start, end, direction, &cancel, &progress,
    )? {
        return Ok(SearchCompletion::Found {
            offset,
            wrapped: false,
        });
    }
    if wrap && !cancel.load(Ordering::Relaxed) {
        let (wrap_from, wrap_to, wrap_dir) = match direction {
            SearchDirection::Forward => (0, caret.min(len), SearchDirection::Forward),
            SearchDirection::Backward => (
                caret.saturating_add(1).min(len),
                len,
                SearchDirection::Backward,
            ),
        };
        if let Some(offset) = scan_pattern(
            &*document, &pattern, wrap_from, wrap_to, wrap_dir, &cancel, &progress,
        )? {
            return Ok(SearchCompletion::Found {
                offset,
                wrapped: true,
            });
        }
    }
    if cancel.load(Ordering::Relaxed) {
        Err("cancelled".into())
    } else {
        Ok(SearchCompletion::NotFound)
    }
}

impl SearchPattern {
    fn len(&self) -> usize {
        match self {
            Self::Bytes(b) => b.len(),
            Self::Ascii(b) => b.len(),
        }
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn row_count(len: u64) -> u64 {
    len.div_ceil(BYTES_PER_ROW as u64)
}

fn visible_rows_from_height(height: i32) -> u64 {
    ((height as f32 - TOP_PAD).max(ROW_HEIGHT) / ROW_HEIGHT).floor() as u64
}

fn page_rows(state: &DocumentState) -> u64 {
    state.visible_rows.max(1)
}

impl AppState {
    fn scroll_pages(&self, direction: f64, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.file_len == 0 {
            return;
        }
        let page = page_rows(&state).max(1);
        let total_rows = row_count(state.file_len);
        let max_top = total_rows.saturating_sub(page);
        if direction < 0.0 {
            state.top_row = state.top_row.saturating_sub(page);
        } else if direction > 0.0 {
            state.top_row = state.top_row.saturating_add(page).min(max_top);
        } else {
            return;
        }
        if let Some(adj) = &state.adjustment {
            adj.set_value(state.top_row as f64);
        }
        drop(state);
        grid.widget.queue_draw();
    }

    fn refresh_inspector(&self) {
        self.refresh_inspector_with_plugins();
    }

    fn refresh_inspector_with_plugins(&self) {
        let (document, caret, file_len, inspector_label, bookmarks, bookmarks_label, plugin_fields, path, selection, plugins) = {
            let state = self.inner.borrow();
            (
                state.document.clone(),
                state.caret,
                state.file_len,
                state.inspector_label.clone(),
                state.bookmarks.clone(),
                state.bookmarks_label.clone(),
                state.plugin_inspector_fields.clone(),
                state.path.clone(),
                selection_range(&state),
                state.plugin_manager.enabled_with_capability("inspect"),
            )
        };
        let mut text = inspector_text(document.as_ref(), caret, file_len);
        if !plugin_fields.is_empty() {
            text.push_str("\n--- Plugin ---\n");
            for field in &plugin_fields {
                text.push_str(&format!("{}: {}\n", field.label, field.value));
            }
        }
        if let Some(label) = inspector_label {
            label.set_text(&text);
        }
        let btext = bookmarks_text(&bookmarks, caret);
        if let Some(label) = bookmarks_label {
            label.set_text(&btext);
        }

        if plugins.is_empty() || file_len == 0 {
            let mut st = self.inner.borrow_mut();
            if st.plugin_inspector_fields != plugin_fields && plugins.is_empty() {
                // nothing
            }
            if plugins.is_empty() && !st.plugin_inspector_fields.is_empty() {
                st.plugin_inspector_fields.clear();
            }
            return;
        }

        let generation = {
            let mut st = self.inner.borrow_mut();
            st.plugin_inspector_generation = st.plugin_inspector_generation.wrapping_add(1);
            st.plugin_inspector_generation
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<plugin::InspectorField>, String>>();
        thread::spawn(move || {
            let mut out = Vec::new();
            for p in plugins {
                match p.inspect(path.as_deref(), caret, file_len, selection) {
                    Ok(mut fields) => out.append(&mut fields),
                    Err(err) => out.push(plugin::InspectorField {
                        label: p.manifest.name.clone(),
                        value: format!("error: {err}"),
                    }),
                }
            }
            let _ = tx.send(Ok(out));
        });

        let app = self.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(fields)) => {
                    let mut st = app.inner.borrow_mut();
                    if st.plugin_inspector_generation != generation {
                        return glib::ControlFlow::Break;
                    }
                    st.plugin_inspector_fields = fields;
                    // Re-render inspector with new plugin fields without spawning another fetch.
                    let text = inspector_text(st.document.as_ref(), st.caret, st.file_len);
                    let mut full = text;
                    if !st.plugin_inspector_fields.is_empty() {
                        full.push_str("\n--- Plugin ---\n");
                        for field in &st.plugin_inspector_fields {
                            full.push_str(&format!("{}: {}\n", field.label, field.value));
                        }
                    }
                    if let Some(label) = &st.inspector_label {
                        label.set_text(&full);
                    }
                    glib::ControlFlow::Break
                }
                Ok(Err(_)) => glib::ControlFlow::Break,
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn refresh_plugin_annotations(&self, grid: &HexGrid) {
        let (path, top_row, visible_rows, file_len, plugins) = {
            let state = self.inner.borrow();
            (
                state.path.clone(),
                state.top_row,
                state.visible_rows,
                state.file_len,
                state.plugin_manager.enabled_with_capability("annotations"),
            )
        };
        if plugins.is_empty() || file_len == 0 {
            let mut st = self.inner.borrow_mut();
            if !st.plugin_annotations.is_empty() {
                st.plugin_annotations.clear();
                drop(st);
                grid.queue_draw();
            }
            return;
        }
        let start = top_row.saturating_mul(BYTES_PER_ROW as u64);
        let end = top_row
            .saturating_add(visible_rows.saturating_add(4))
            .saturating_mul(BYTES_PER_ROW as u64)
            .min(file_len.saturating_sub(1));
        let generation = {
            let mut st = self.inner.borrow_mut();
            st.plugin_annotation_generation = st.plugin_annotation_generation.wrapping_add(1);
            st.plugin_annotation_generation
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<PluginAnnotation>, String>>();
        thread::spawn(move || {
            let mut out = Vec::new();
            for p in plugins {
                match p.get_annotations(path.as_deref(), start, end) {
                    Ok(mut anns) => out.append(&mut anns),
                    Err(_) => {
                        // ignore annotation fetch errors for rendering; inspector shows errors.
                    }
                }
            }
            let _ = tx.send(Ok(out));
        });
        let app = self.clone();
        let grid = grid.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(annotations)) => {
                    let mut st = app.inner.borrow_mut();
                    if st.plugin_annotation_generation != generation {
                        return glib::ControlFlow::Break;
                    }
                    // Merge: keep annotations outside the refreshed range, replace inside.
                    st.plugin_annotations.retain(|k, _| *k < start || *k > end);
                    for ann in annotations {
                        let comment = if !ann.comment.is_empty() { ann.comment } else { ann.label };
                        if !comment.is_empty() {
                            st.plugin_annotations.insert(ann.offset, comment);
                        }
                    }
                    drop(st);
                    grid.queue_draw();
                    glib::ControlFlow::Break
                }
                Ok(Err(_)) => glib::ControlFlow::Break,
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn refresh_result_label(&self) {
        let state = self.inner.borrow();
        let text = if state.search_results.is_empty() {
            "0/0".to_string()
        } else {
            format!("{}/{}", state.search_result_index + 1, state.search_results.len())
        };
        if let Some(label) = &state.search_result_label {
            label.set_text(&text);
        }
    }

    fn toggle_bookmark(&self) {
        let mut state = self.inner.borrow_mut();
        if state.file_len == 0 {
            set_status(&state, "Open a file before bookmarking");
            return;
        }
        let caret = state.caret;
        if let Some(pos) = state.bookmarks.iter().position(|&o| o == caret) {
            state.bookmarks.remove(pos);
            set_status(&state, &format!("Bookmark removed at 0x{caret:X}"));
        } else {
            state.bookmarks.push(caret);
            state.bookmarks.sort_unstable();
            state.bookmarks.dedup();
            set_status(&state, &format!("Bookmark added at 0x{caret:X}"));
        }
        drop(state);
        self.refresh_inspector();
    }

    fn goto_bookmark(&self, direction: SearchDirection, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.bookmarks.is_empty() {
            set_status(&state, "No bookmarks");
            return;
        }
        let caret = state.caret;
        let target = match direction {
            SearchDirection::Forward => state
                .bookmarks
                .iter()
                .copied()
                .find(|&o| o > caret)
                .or_else(|| state.bookmarks.first().copied()),
            SearchDirection::Backward => state
                .bookmarks
                .iter()
                .copied()
                .rev()
                .find(|&o| o < caret)
                .or_else(|| state.bookmarks.last().copied()),
        };
        if let Some(offset) = target {
            reveal_offset(&mut state, offset);
            let idx = state.bookmarks.iter().position(|&o| o == offset).unwrap_or(0) + 1;
            let total = state.bookmarks.len();
            set_status(&state, &format!("Bookmark {idx}/{total} at 0x{offset:X}"));
        }
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
    }

    fn clear_bookmarks(&self) {
        let mut state = self.inner.borrow_mut();
        state.bookmarks.clear();
        set_status(&state, "Bookmarks cleared");
        drop(state);
        self.refresh_inspector();
    }

    fn goto_search_result(&self, direction: SearchDirection, grid: &HexGrid) {
        let mut state = self.inner.borrow_mut();
        if state.search_results.is_empty() {
            return;
        }
        let total = state.search_results.len();
        state.search_result_index = match direction {
            SearchDirection::Forward => (state.search_result_index + 1) % total,
            SearchDirection::Backward => {
                if state.search_result_index == 0 { total - 1 } else { state.search_result_index - 1 }
            }
        };
        let offset = state.search_results[state.search_result_index];
        state.highlighter = Some(offset);
        reveal_offset(&mut state, offset);
        let idx = state.search_result_index + 1;
        set_status(&state, &format!("Match {idx}/{total} at 0x{offset:X}"));
        let label_text = format!("{idx}/{total}");
        let label = state.search_result_label.clone();
        drop(state);
        if let Some(label) = label {
            label.set_text(&label_text);
        }
        grid.widget.queue_draw();
        self.refresh_inspector();
    }

    fn has_search_results_for(&self, query: &str) -> bool {
        let state = self.inner.borrow();
        !state.search_results.is_empty()
            && state
                .search_results_query
                .as_deref()
                .is_some_and(|q| q == query.trim())
    }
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

fn selection_range(state: &DocumentState) -> Option<(u64, u64)> {
    let anchor = state.selection_anchor?;
    let a = anchor.min(state.caret);
    let b = anchor.max(state.caret);
    Some((a, b))
}

fn parse_hex_bytes(text: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != ':' )
        .collect();
    let cleaned = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
        .unwrap_or(&cleaned)
        .to_string();
    if cleaned.is_empty() {
        return Err("Clipboard does not contain hex bytes".into());
    }
    if cleaned.len() % 2 != 0 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Clipboard does not contain valid hex bytes".into());
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for pair in cleaned.as_bytes().chunks_exact(2) {
        let pair = std::str::from_utf8(pair).map_err(|_| "Invalid hex bytes".to_string())?;
        out.push(u8::from_str_radix(pair, 16).map_err(|_| "Invalid hex bytes".to_string())?);
    }
    Ok(out)
}

fn format_hex_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{b:02X}"));
    }
    s
}

fn read_bytes_at(document: &Arc<std::sync::Mutex<EditableDocument>>, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let Ok(doc) = document.lock() else {
        return Vec::new();
    };
    let n = doc.read_at(offset, &mut buf).unwrap_or(0);
    buf.truncate(n);
    buf
}

fn inspector_text(document: Option<&Arc<std::sync::Mutex<EditableDocument>>>, caret: u64, file_len: u64) -> String {
    if file_len == 0 || document.is_none() {
        return "No file open".to_string();
    }
    let document = document.expect("checked above");
    let bytes = read_bytes_at(document, caret, 8);
    let Some(b0) = bytes.first().copied() else {
        return format!("Offset:  0x{caret:X} ({caret})\nByte:    (unavailable)");
    };
    let mut out = String::new();
    out.push_str(&format!("Offset:  0x{caret:X} ({caret})\n"));
    out.push_str(&format!("Byte:    0x{b0:02X}  {b0:>3}  {b0:08b}\n"));
    out.push_str(&format!("Signed8: {}\n", b0 as i8));
    let ascii = if (0x20..=0x7E).contains(&b0) { b0 as char } else { '.' };
    out.push_str(&format!("ASCII:   '{ascii}'\n"));
    if bytes.len() >= 2 {
        let le = u16::from_le_bytes([bytes[0], bytes[1]]);
        let be = u16::from_be_bytes([bytes[0], bytes[1]]);
        out.push_str(&format!("u16 LE:  {le} (0x{le:04X})\n"));
        out.push_str(&format!("u16 BE:  {be} (0x{be:04X})\n"));
        out.push_str(&format!("i16 LE:  {}\n", le as i16));
        out.push_str(&format!("i16 BE:  {}\n", be as i16));
    }
    if bytes.len() >= 4 {
        let arr: [u8; 4] = bytes[0..4].try_into().unwrap();
        let le = u32::from_le_bytes(arr);
        let be = u32::from_be_bytes(arr);
        out.push_str(&format!("u32 LE:  {le} (0x{le:08X})\n"));
        out.push_str(&format!("u32 BE:  {be} (0x{be:08X})\n"));
        out.push_str(&format!("i32 LE:  {}\n", le as i32));
        out.push_str(&format!("i32 BE:  {}\n", be as i32));
    }
    if bytes.len() >= 8 {
        let arr: [u8; 8] = bytes[0..8].try_into().unwrap();
        let le = u64::from_le_bytes(arr);
        let be = u64::from_be_bytes(arr);
        out.push_str(&format!("u64 LE:  {le} (0x{le:016X})\n"));
        out.push_str(&format!("u64 BE:  {be} (0x{be:016X})\n"));
        out.push_str(&format!("i64 LE:  {}\n", le as i64));
        out.push_str(&format!("i64 BE:  {}", be as i64));
    }
    out
}

fn bookmarks_text(bookmarks: &[u64], caret: u64) -> String {
    if bookmarks.is_empty() {
        return "No bookmarks.\nCtrl+B toggle, F2/Shift+F2 next/prev.".to_string();
    }
    let mut out = String::new();
    for (i, &offset) in bookmarks.iter().enumerate() {
        let marker = if offset == caret { '>' } else { ' ' };
        out.push_str(&format!("{marker} {:>2}. 0x{:X} ({})\n", i + 1, offset, offset));
    }
    out.push_str("Ctrl+B toggle, F2/Shift+F2 next/prev.");
    out
}

impl AppState {
    fn selection_or_caret(&self) -> Option<(u64, u64)> {
        let state = self.inner.borrow();
        if state.file_len == 0 {
            return None;
        }
        Some(selection_range(&state).unwrap_or((state.caret, state.caret)))
    }

    fn copy_selection_to_clipboard(&self, widget: &HexGridWidget) -> Result<usize, String> {
        let (start, end) = self.selection_or_caret().ok_or("Open a file first")?;
        let len = (end - start + 1) as usize;
        let mut buf = vec![0u8; len];
        let state = self.inner.borrow();
        let document = state.document.clone().ok_or("Open a file first")?;
        drop(state);
        let doc = document.lock().map_err(|_| "Document lock poisoned".to_string())?;
        let read = doc.read_at(start, &mut buf).map_err(|e| e.to_string())?;
        buf.truncate(read);
        let text = format_hex_bytes(&buf);
        widget.clipboard().set_text(&text);
        Ok(buf.len())
    }

    fn apply_plugin_invocation_result(&self, result: PluginInvocationResult, grid: &HexGrid) -> Result<String, String> {
        let mut message = result.message.clone();
        if !result.edits.is_empty() {
            let changed = self.apply_plugin_edits(&result.edits, grid)?;
            message = format!("{message} ({changed} byte(s) changed)");
        }
        {
            let mut st = self.inner.borrow_mut();
            for bm in &result.bookmarks {
                if !st.bookmarks.contains(bm) {
                    st.bookmarks.push(*bm);
                }
            }
            st.bookmarks.sort();
            st.bookmarks.dedup();
            for ann in &result.annotations {
                let comment = if !ann.comment.is_empty() { ann.comment.clone() } else { ann.label.clone() };
                if !comment.is_empty() {
                    st.plugin_annotations.insert(ann.offset, comment);
                }
            }
        }
        self.refresh_inspector();
        if self.inner.borrow().plugin_manager.has_enabled_annotation_plugin() {
            self.refresh_plugin_annotations(grid);
        }
        grid.queue_draw();
        Ok(message)
    }

    fn run_plugin_command(&self, plugin: PluginHandle, command_id: String, arg: Option<String>, grid: &HexGrid) {
        let (path, caret, file_len, selection, selection_bytes) = {
            let st = self.inner.borrow();
            let sel = selection_range(&st);
            let bytes = sel.and_then(|(a, b)| {
                let len = (b - a + 1) as usize;
                let doc = st.document.clone()?;
                let mut buf = vec![0u8; len];
                let d = doc.lock().ok()?;
                let n = d.read_at(a, &mut buf).ok()?;
                buf.truncate(n);
                Some(buf)
            });
            (st.path.clone(), st.caret, st.file_len, sel, bytes)
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<PluginInvocationResult, String>>();
        thread::spawn(move || {
            let r = plugin.invoke_command(PluginCommandContext {
                command: &command_id,
                file: path.as_deref(),
                offset: caret,
                file_len,
                selection,
                selection_bytes: selection_bytes.as_deref(),
                arg: arg.as_deref(),
            });
            let _ = tx.send(r);
        });
        let app = self.clone();
        let grid = grid.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(result)) => {
                    match app.apply_plugin_invocation_result(result, &grid) {
                        Ok(msg) => { let st = app.inner.borrow(); set_status(&st, &msg); }
                        Err(err) => { let st = app.inner.borrow(); set_status(&st, &format!("Plugin command failed: {err}")); }
                    }
                    glib::ControlFlow::Break
                }
                Ok(Err(err)) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Plugin command failed: {err}"));
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn run_plugin_transform(&self, plugin: PluginHandle, grid: &HexGrid) {
        let (path, selection, bytes) = {
            let st = self.inner.borrow();
            let sel = selection_range(&st).or_else(|| {
                if st.file_len > 0 { Some((st.caret, st.caret)) } else { None }
            });
            let Some((a, b)) = sel else {
                set_status(&st, "Open a file and select bytes to transform");
                return;
            };
            let len = (b - a + 1) as usize;
            let doc = match st.document.clone() {
                Some(d) => d,
                None => { set_status(&st, "Open a file first"); return; }
            };
            let mut buf = vec![0u8; len];
            let n = match doc.lock().ok().and_then(|d| d.read_at(a, &mut buf).ok()) {
                Some(n) => n,
                None => { set_status(&st, "Failed to read selection"); return; }
            };
            buf.truncate(n);
            (st.path.clone(), (a, b), buf)
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<Vec<u8>, String>>();
        let offset = selection.0;
        thread::spawn(move || {
            let r = plugin.transform_selection(path.as_deref(), offset, &bytes);
            let _ = tx.send(r);
        });
        let app = self.clone();
        let grid = grid.clone();
        let expected_len = (selection.1 - selection.0 + 1) as usize;
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(new_bytes)) => {
                    if new_bytes.len() != expected_len {
                        let st = app.inner.borrow();
                        set_status(&st, &format!("Transform failed: expected {} bytes, got {}", expected_len, new_bytes.len()));
                        return glib::ControlFlow::Break;
                    }
                    let edits = vec![plugin::PluginEdit { offset: selection.0, bytes: new_bytes }];
                    match app.apply_plugin_edits(&edits, &grid) {
                        Ok(changed) => { let st = app.inner.borrow(); set_status(&st, &format!("Transform applied ({} byte(s) changed)", changed)); }
                        Err(err) => { let st = app.inner.borrow(); set_status(&st, &format!("Transform failed: {err}")); }
                    }
                    glib::ControlFlow::Break
                }
                Ok(Err(err)) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Transform failed: {err}"));
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn run_plugin_analyze(&self, plugin: PluginHandle, grid: &HexGrid) {
        let (path, file_len, offset, length) = {
            let st = self.inner.borrow();
            let (offset, length) = if let Some((a, b)) = selection_range(&st) {
                (a, b - a + 1)
            } else {
                (0, st.file_len)
            };
            (st.path.clone(), st.file_len, offset, length)
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<plugin::PluginAnalyzeResult, String>>();
        thread::spawn(move || {
            let r = plugin.analyze(path.as_deref(), file_len, offset, length);
            let _ = tx.send(r);
        });
        let app = self.clone();
        let grid = grid.clone();
        glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
            match rx.try_recv() {
                Ok(Ok(result)) => {
                    {
                        let mut st = app.inner.borrow_mut();
                        for bm in &result.bookmarks {
                            if !st.bookmarks.contains(bm) {
                                st.bookmarks.push(*bm);
                            }
                        }
                        st.bookmarks.sort();
                        st.bookmarks.dedup();
                        for ann in &result.annotations {
                            let comment = if !ann.comment.is_empty() { ann.comment.clone() } else { ann.label.clone() };
                            if !comment.is_empty() {
                                st.plugin_annotations.insert(ann.offset, comment);
                            }
                        }
                        set_status(&st, &result.message);
                    }
                    app.refresh_inspector();
                    app.refresh_plugin_annotations(&grid);
                    grid.queue_draw();
                    glib::ControlFlow::Break
                }
                Ok(Err(err)) => {
                    let st = app.inner.borrow();
                    set_status(&st, &format!("Analyze failed: {err}"));
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }

    fn apply_plugin_edits(&self, edits: &[plugin::PluginEdit], grid: &HexGrid) -> Result<usize, String> {
        let state = self.inner.borrow_mut();
        if !state.edit_mode {
            return Err("View mode: enable Edit Mode to apply plugin edits".into());
        }
        let document = state.document.clone().ok_or("Open a file first")?;
        let file_len = state.file_len;
        if file_len == 0 {
            return Err("Open a file first".into());
        }
        let mut total = 0usize;
        let mut doc = document.lock().map_err(|_| "Document lock poisoned".to_string())?;
        for edit in edits {
            if edit.bytes.is_empty() {
                continue;
            }
            let end = edit.offset.checked_add(edit.bytes.len() as u64).ok_or("Edit offset overflow")?;
            if end > file_len {
                return Err(format!(
                    "Plugin edit out of range: 0x{:X}..0x{:X} (file len 0x{:X})",
                    edit.offset,
                    end - 1,
                    file_len
                ));
            }
            for (i, &new_byte) in edit.bytes.iter().enumerate() {
                let offset = edit.offset + i as u64;
                let before = doc.read_byte(offset).map_err(|e| e.to_string())?;
                if before != new_byte {
                    doc.apply_edit(offset, before, new_byte).map_err(|e| e.to_string())?;
                    total += 1;
                }
            }
        }
        drop(doc);
        AppState::update_edit_actions(&state);
        set_status(&state, &format!("Applied plugin edits: {} byte(s) changed", total));
        drop(state);
        grid.queue_draw();
        self.refresh_inspector();
        self.refresh_plugin_annotations(grid);
        Ok(total)
    }

    fn paste_hex_overwrite(&self, text: &str, grid: &HexGrid) -> Result<usize, String> {
        let bytes = parse_hex_bytes(text)?;
        if bytes.is_empty() {
            return Err("Clipboard does not contain hex bytes".into());
        }
        let mut state = self.inner.borrow_mut();
        if !state.edit_mode {
            return Err("View mode: enable Edit Mode to paste".into());
        }
        let document = state.document.clone().ok_or("Open a file first")?;
        let file_len = state.file_len;
        if file_len == 0 {
            return Err("Open a file first".into());
        }
        let (start, _end) = selection_range(&state).unwrap_or((state.caret, state.caret));
        if start >= file_len {
            return Err("Offset out of range".into());
        }
        let max = (file_len - start) as usize;
        let count = bytes.len().min(max);
        if count == 0 {
            return Err("Nothing to paste".into());
        }
        let mut doc = document.lock().map_err(|_| "Document lock poisoned".to_string())?;
        for (i, &new_byte) in bytes.iter().take(count).enumerate() {
            let offset = start + i as u64;
            let before = doc.read_byte(offset).map_err(|e| e.to_string())?;
            if before != new_byte {
                doc.apply_edit(offset, before, new_byte).map_err(|e| e.to_string())?;
            }
        }
        drop(doc);
        state.selection_anchor = None;
        state.caret = (start + count as u64 - 1).min(file_len - 1);
        state.nibble_high = true;
        AppState::update_edit_actions(&state);
        let status = format!("Pasted {} byte(s) at 0x{start:X}", count);
        set_status(&state, &status);
        let row = state.caret / BYTES_PER_ROW as u64;
        let page = page_rows(&state);
        if row < state.top_row {
            state.top_row = row;
        } else if row >= state.top_row.saturating_add(page) {
            state.top_row = row.saturating_sub(page.saturating_sub(1));
        }
        if let Some(adj) = &state.adjustment {
            adj.set_value(state.top_row as f64);
        }
        drop(state);
        grid.widget.queue_draw();
        self.refresh_inspector();
        Ok(count)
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
    let edit_mode_check = gtk::CheckButton::with_label("Edit Mode");
    edit_mode_check.set_active(app_state.inner.borrow().edit_mode);
    edit_mode_check.set_tooltip_text(Some("Allow overwriting bytes in the current file"));
    let goto_entry = Entry::builder()
        .placeholder_text("Go to offset (hex, e.g. 1A2F)")
        .width_chars(24)
        .build();
    let search_mode_combo = gtk::ComboBoxText::new();
    search_mode_combo.append(Some("hex"), "HEX");
    search_mode_combo.append(Some("text"), "Text");
    search_mode_combo.set_active_id(Some("hex"));
    search_mode_combo.set_tooltip_text(Some("Search mode: hexadecimal bytes or plain text"));

    let search_entry = Entry::builder()
        .placeholder_text("Find hex bytes: 48 65 78")
        .hexpand(true)
        .build();
    let entry_for_mode = search_entry.clone();
    search_mode_combo.connect_changed(move |combo| {
        let text = match combo.active_id().as_deref() {
            Some("text") => "Find text string",
            _ => "Find hex bytes: 48 65 78",
        };
        entry_for_mode.set_placeholder_text(Some(text));
    });
    let find_button = Button::with_label("Next");
    let previous_button = Button::with_label("Prev");
    let count_button = Button::with_label("Count");
    let cancel_button = Button::with_label("Cancel");
    cancel_button.set_sensitive(false);
    let wrap_check = gtk::CheckButton::with_label("Wrap");
    let search_result_label = Label::new(Some("0/0"));
    search_result_label.set_tooltip_text(Some("Current search result / total (after Count)"));
    search_result_label.add_css_class("dim-label");
    let history_combo = gtk::ComboBoxText::with_entry();
    history_combo.set_hexpand(true);
    let title_label = Label::new(Some("No file open"));
    title_label.set_halign(Align::Start);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    title_label.set_width_chars(24);

    let sidebar_toggle = gtk::ToggleButton::with_label("Sidebar");
    sidebar_toggle.set_active(true);
    sidebar_toggle.set_tooltip_text(Some("Show/hide inspector sidebar"));

    header.append(&open_button);
    header.append(&save_button);
    header.append(&undo_button);
    header.append(&redo_button);
    header.append(&edit_mode_check);
    header.append(&title_label);
    header.append(&goto_entry);
    header.append(&sidebar_toggle);

    let search_bar = GtkBox::new(Orientation::Horizontal, 8);
    search_bar.set_margin_start(10);
    search_bar.set_margin_end(10);
    search_bar.set_margin_top(0);
    search_bar.set_margin_bottom(8);
    search_bar.append(&history_combo);
    search_bar.append(&search_mode_combo);
    search_bar.append(&search_entry);
    search_bar.append(&previous_button);
    search_bar.append(&find_button);
    search_bar.append(&count_button);
    search_bar.append(&search_result_label);
    search_bar.append(&wrap_check);
    search_bar.append(&cancel_button);

    let content = GtkBox::new(Orientation::Horizontal, 0);
    let scrollbar = gtk::Scrollbar::new(Orientation::Vertical, None::<&gtk::Adjustment>);
    let adjustment = scrollbar.adjustment();
    scrollbar.set_vexpand(true);

    let grid = HexGrid::new(app_state.clone());
    grid.widget.set_hexpand(true);
    grid.widget.set_vexpand(true);
    grid.widget.set_focusable(true);

    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Automatic)
        .vscrollbar_policy(PolicyType::Never)
        .propagate_natural_width(false)
        .propagate_natural_height(false)
        .min_content_width(200)
        .child(&grid.widget)
        .hexpand(true)
        .vexpand(true)
        .build();

    let side_panel = GtkBox::new(Orientation::Vertical, 6);
    side_panel.set_margin_start(8);
    side_panel.set_margin_end(8);
    side_panel.set_margin_top(8);
    side_panel.set_margin_bottom(8);
    side_panel.set_width_request(280);

    let inspector_title = Label::new(Some("Byte inspector"));
    inspector_title.set_halign(Align::Start);
    inspector_title.add_css_class("heading");
    let inspector_label = Label::new(Some("No file open"));
    inspector_label.set_halign(Align::Start);
    inspector_label.set_valign(Align::Start);
    inspector_label.set_selectable(true);
    inspector_label.set_xalign(0.0);
    inspector_label.set_wrap(false);
    let attrs = gtk::pango::AttrList::new();
    attrs.insert(gtk::pango::AttrFontDesc::new(
        &gtk::pango::FontDescription::from_string("Monospace 9"),
    ));
    inspector_label.set_attributes(Some(&attrs));

    let bookmarks_title = Label::new(Some("Bookmarks"));
    bookmarks_title.set_halign(Align::Start);
    bookmarks_title.add_css_class("heading");
    let bookmarks_label = Label::new(Some("No bookmarks.\nCtrl+B toggle, F2/Shift+F2 next/prev."));
    bookmarks_label.set_halign(Align::Start);
    bookmarks_label.set_valign(Align::Start);
    bookmarks_label.set_selectable(true);
    bookmarks_label.set_xalign(0.0);
    let battrs = gtk::pango::AttrList::new();
    battrs.insert(gtk::pango::AttrFontDesc::new(
        &gtk::pango::FontDescription::from_string("Monospace 9"),
    ));
    bookmarks_label.set_attributes(Some(&battrs));

    side_panel.append(&inspector_title);
    side_panel.append(&inspector_label);
    side_panel.append(&Separator::new(Orientation::Horizontal));
    side_panel.append(&bookmarks_title);
    side_panel.append(&bookmarks_label);

    let side_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .child(&side_panel)
        .vexpand(true)
        .min_content_width(300)
        .build();

    let side_sep = Separator::new(Orientation::Vertical);
    content.append(&scroll);
    content.append(&scrollbar);
    content.append(&side_sep);
    content.append(&side_scroll);

    {
        let side_scroll_toggle = side_scroll.clone();
        let side_sep_toggle = side_sep.clone();
        sidebar_toggle.connect_toggled(move |btn| {
            let visible = btn.is_active();
            side_scroll_toggle.set_visible(visible);
            side_sep_toggle.set_visible(visible);
        });
    }

    let status = Label::new(Some("Ready — open a file to begin"));
    status.set_halign(Align::Start);
    status.set_margin_start(10);
    status.set_margin_end(10);
    status.set_margin_top(6);
    status.set_margin_bottom(6);
    status.add_css_class("dim-label");

    root.append(&header);
    root.append(&search_bar);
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
        state.cancel_button = Some(cancel_button.clone());
        state.wrap_check = Some(wrap_check.clone());
        state.search_entry = Some(search_entry.clone());
        state.search_mode_combo = Some(search_mode_combo.clone());
        state.history_combo = Some(history_combo.clone());
        state.edit_mode_check = Some(edit_mode_check.clone());
        state.search_result_label = Some(search_result_label.clone());
        state.inspector_label = Some(inspector_label.clone());
        state.bookmarks_label = Some(bookmarks_label.clone());
    }

    let state_for_edit_mode = app_state.clone();
    let grid_for_edit_mode = grid.clone();
    edit_mode_check.connect_toggled(move |check| {
        let mut st = state_for_edit_mode.inner.borrow_mut();
        st.edit_mode = check.is_active();
        AppState::update_edit_actions(&st);
        set_status(
            &st,
            if st.edit_mode {
                "Edit mode enabled"
            } else {
                "View mode (locked)"
            },
        );
        drop(st);
        grid_for_edit_mode.widget.queue_draw();
    });

    connect_scroll_adjustment(&app_state, &adjustment, &grid);

    let scroll_controller =
        gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    let state_for_scroll = app_state.clone();
    let grid_for_scroll = grid.clone();
    scroll_controller.connect_scroll(move |_, _dx, dy| {
        if dy == 0.0 {
            return glib::Propagation::Proceed;
        }
        state_for_scroll.scroll_pages(dy, &grid_for_scroll);
        glib::Propagation::Stop
    });
    grid.widget.add_controller(scroll_controller);

    let state_for_resize = app_state.clone();
    let grid_for_resize = grid.clone();
    grid.widget.connect_notify_local(Some("height"), move |widget, _| {
        let height = widget.height();
        if height <= 0 {
            return;
        }
        let rows = visible_rows_from_height(height);
        let Ok(mut state) = state_for_resize.inner.try_borrow_mut() else {
            return;
        };
        if state.visible_rows == rows {
            return;
        }
        state.visible_rows = rows;
        let total_rows = row_count(state.file_len).max(1) as f64;
        if let Some(adj) = &state.adjustment {
            let page = rows as f64;
            adj.configure(adj.value(), 0.0, total_rows, 1.0, page, page);
        }
        drop(state);
        grid_for_resize.widget.queue_draw();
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
        let (w, h) = (window_for_close.width(), window_for_close.height());
        state_for_close.save_window_size(w, h);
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
    let wrap_for_search = wrap_check.clone();
    let run_query = move |direction: SearchDirection| {
        let entry = entry_for_search.clone();
        let grid = grid_for_search.clone();
        let state = state_for_search.clone();
        let wrap = wrap_for_search.is_active();
        let query = entry.text().to_string();
        let mode = search_mode_from_combo(&state.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if state.has_search_results_for(&query) {
                    state.goto_search_result(direction, &grid);
                } else {
                    {
                        let mut st = state.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    state.refresh_result_label();
                    state.search(pattern, &grid, direction, wrap, false);
                    state.remember_search(&query);
                }
            }
            Ok(_) => {
                let inner = state.inner.borrow();
                set_status(&inner, "Enter a search value");
            }
            Err(error) => {
                let inner = state.inner.borrow();
                set_status(&inner, &error);
            }
        }
    };
    let run_next = run_query.clone();
    find_button.connect_clicked(move |_| run_next(SearchDirection::Forward));
    let run_prev = run_query.clone();
    previous_button.connect_clicked(move |_| run_prev(SearchDirection::Backward));

    let grid_for_count = grid.clone();
    let state_for_count = app_state.clone();
    let entry_for_count = search_entry.clone();
    count_button.connect_clicked(move |_| {
        let query = entry_for_count.text().to_string();
        let mode = search_mode_from_combo(&state_for_count.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                state_for_count.count_matches(pattern, &query, &grid_for_count)
            }
            Ok(_) => {
                let state = state_for_count.inner.borrow();
                set_status(&state, "Enter a search value");
            }
            Err(error) => {
                let state = state_for_count.inner.borrow();
                set_status(&state, &error);
            }
        }
    });

    let state_for_cancel = app_state.clone();
    cancel_button.connect_clicked(move |_| state_for_cancel.cancel_search());

    let entry_for_history = search_entry.clone();
    history_combo.connect_changed(move |combo| {
        if let Some(text) = combo.active_text() {
            entry_for_history.set_text(&text);
        }
    });

    let grid_for_activate = grid.clone();
    let state_for_activate = app_state.clone();
    let wrap_for_activate = wrap_check.clone();
    search_entry.connect_activate(move |entry| {
        let query = entry.text().to_string();
        let wrap = wrap_for_activate.is_active();
        let mode = search_mode_from_combo(&state_for_activate.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if state_for_activate.has_search_results_for(&query) {
                    state_for_activate.goto_search_result(SearchDirection::Forward, &grid_for_activate);
                } else {
                    {
                        let mut st = state_for_activate.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    state_for_activate.refresh_result_label();
                    state_for_activate.search(
                        pattern,
                        &grid_for_activate,
                        SearchDirection::Forward,
                        wrap,
                        false,
                    );
                    state_for_activate.remember_search(&query);
                }
            }
            Ok(_) => {
                let state = state_for_activate.inner.borrow();
                set_status(&state, "Enter a search value");
            }
            Err(error) => {
                let state = state_for_activate.inner.borrow();
                set_status(&state, &error);
            }
        }
    });

    // --- Menu bar (feature 4) ---
    let menu_model = gio::Menu::new();

    let file_menu = gio::Menu::new();
    file_menu.append(Some("Open…"), Some("win.open"));
    file_menu.append(Some("Save"), Some("win.save"));
    file_menu.append(Some("Quit"), Some("win.quit"));
    menu_model.append_submenu(Some("File"), &file_menu);

    let edit_menu = gio::Menu::new();
    edit_menu.append(Some("Undo"), Some("win.undo"));
    edit_menu.append(Some("Redo"), Some("win.redo"));
    edit_menu.append(Some("Copy"), Some("hex.copy"));
    edit_menu.append(Some("Paste"), Some("hex.paste"));
    edit_menu.append(Some("Find"), Some("win.find"));
    edit_menu.append(Some("Find Next"), Some("win.find-next"));
    edit_menu.append(Some("Find Previous"), Some("win.find-prev"));
    menu_model.append_submenu(Some("Edit"), &edit_menu);

    let view_menu = gio::Menu::new();
    view_menu.append(Some("Go to Offset"), Some("win.goto"));
    view_menu.append(Some("Toggle Bookmark"), Some("win.bookmark-toggle"));
    view_menu.append(Some("Next Bookmark"), Some("win.bookmark-next"));
    view_menu.append(Some("Previous Bookmark"), Some("win.bookmark-prev"));
    view_menu.append(Some("Clear Bookmarks"), Some("win.bookmark-clear"));
    menu_model.append_submenu(Some("View"), &view_menu);

    let tools_menu = gio::Menu::new();
    tools_menu.append(Some("Count Matches"), Some("win.count"));
    tools_menu.append(Some("Plugin Commands…"), Some("win.plugin-commands"));
    tools_menu.append(Some("Transform Selection (Plugin)…"), Some("win.plugin-transform"));
    tools_menu.append(Some("Analyze with Plugin…"), Some("win.plugin-analyze"));
    tools_menu.append(Some("Settings…"), Some("win.settings"));
    menu_model.append_submenu(Some("Tools"), &tools_menu);

    let help_menu = gio::Menu::new();
    help_menu.append(Some("About HexForge"), Some("win.about"));
    menu_model.append_submenu(Some("Help"), &help_menu);

    let menu_bar = gtk::PopoverMenuBar::from_model(Some(&menu_model));

    let act_open = gio::SimpleAction::new("open", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_open.connect_activate(move |_, _| {
        let dirty = s
            .inner
            .borrow()
            .document
            .as_ref()
            .is_some_and(|doc| doc.lock().map(|d| d.is_dirty()).unwrap_or(false));
        if dirty {
            let prompt = gtk::MessageDialog::builder()
                .transient_for(&w)
                .modal(true)
                .message_type(gtk::MessageType::Warning)
                .buttons(gtk::ButtonsType::None)
                .text("Unsaved changes")
                .secondary_text("Save changes before opening another file?")
                .build();
            prompt.add_button("Save", gtk::ResponseType::Accept);
            prompt.add_button("Discard", gtk::ResponseType::Reject);
            prompt.add_button("Cancel", gtk::ResponseType::Cancel);
            let st = s.clone();
            let gr = g.clone();
            let ww = w.clone();
            prompt.connect_response(move |dialog, response| {
                dialog.close();
                match response {
                    gtk::ResponseType::Accept => {
                        if st.save(&gr).is_ok() { show_open_chooser(&ww, st.clone(), gr.clone()); }
                    }
                    gtk::ResponseType::Reject => { show_open_chooser(&ww, st.clone(), gr.clone()); }
                    _ => {}
                }
            });
            prompt.present();
        } else {
            show_open_chooser(&w, s.clone(), g.clone());
        }
    });
    window.add_action(&act_open);

    let act_save = gio::SimpleAction::new("save", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_save.connect_activate(move |_, _| {
        if let Err(error) = s.save(&g) {
            let st = s.inner.borrow();
            set_status(&st, &format!("Save failed: {error}"));
        }
    });
    window.add_action(&act_save);

    let act_quit = gio::SimpleAction::new("quit", None);
    let w = window.clone();
    act_quit.connect_activate(move |_, _| { w.close(); });
    window.add_action(&act_quit);

    let act_undo = gio::SimpleAction::new("undo", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_undo.connect_activate(move |_, _| {
        if let Err(error) = s.undo(&g) {
            let st = s.inner.borrow();
            set_status(&st, &format!("Undo failed: {error}"));
        }
    });
    window.add_action(&act_undo);

    let act_redo = gio::SimpleAction::new("redo", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_redo.connect_activate(move |_, _| {
        if let Err(error) = s.redo(&g) {
            let st = s.inner.borrow();
            set_status(&st, &format!("Redo failed: {error}"));
        }
    });
    window.add_action(&act_redo);

    let act_find = gio::SimpleAction::new("find", None);
    let entry_focus = search_entry.clone();
    act_find.connect_activate(move |_, _| { entry_focus.grab_focus(); });
    window.add_action(&act_find);

    let act_goto = gio::SimpleAction::new("goto", None);
    let goto_focus = goto_entry.clone();
    act_goto.connect_activate(move |_, _| { goto_focus.grab_focus(); });
    window.add_action(&act_goto);

    let act_count = gio::SimpleAction::new("count", None);
    let s = app_state.clone();
    let g = grid.clone();
    let entry_c = search_entry.clone();
    act_count.connect_activate(move |_, _| {
        let query = entry_c.text().to_string();
        let mode = search_mode_from_combo(&s.inner.borrow().search_mode_combo);
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => s.count_matches(pattern, &query, &g),
            Ok(_) => { let st = s.inner.borrow(); set_status(&st, "Enter a search value"); }
            Err(error) => { let st = s.inner.borrow(); set_status(&st, &error); }
        }
    });
    window.add_action(&act_count);

    let act_find_next = gio::SimpleAction::new("find-next", None);
    let s = app_state.clone();
    let g = grid.clone();
    let e = search_entry.clone();
    act_find_next.connect_activate(move |_, _| {
        let query = e.text().to_string();
        let mode = search_mode_from_combo(&s.inner.borrow().search_mode_combo);
        let wrap = s.inner.borrow().wrap_check.as_ref().is_some_and(|c| c.is_active());
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if s.has_search_results_for(&query) {
                    s.goto_search_result(SearchDirection::Forward, &g);
                } else {
                    {
                        let mut st = s.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    s.refresh_result_label();
                    s.search(pattern, &g, SearchDirection::Forward, wrap, false);
                    s.remember_search(&query);
                }
            }
            Ok(_) => { let st = s.inner.borrow(); set_status(&st, "Enter a search value"); }
            Err(err) => { let st = s.inner.borrow(); set_status(&st, &err); }
        }
    });
    window.add_action(&act_find_next);

    let act_find_prev = gio::SimpleAction::new("find-prev", None);
    let s = app_state.clone();
    let g = grid.clone();
    let e = search_entry.clone();
    act_find_prev.connect_activate(move |_, _| {
        let query = e.text().to_string();
        let mode = search_mode_from_combo(&s.inner.borrow().search_mode_combo);
        let wrap = s.inner.borrow().wrap_check.as_ref().is_some_and(|c| c.is_active());
        match parse_search_pattern_for_mode(&query, mode) {
            Ok(pattern) if !pattern.is_empty() => {
                if s.has_search_results_for(&query) {
                    s.goto_search_result(SearchDirection::Backward, &g);
                } else {
                    {
                        let mut st = s.inner.borrow_mut();
                        st.search_results.clear();
                        st.search_results_query = None;
                        st.search_result_index = 0;
                    }
                    s.refresh_result_label();
                    s.search(pattern, &g, SearchDirection::Backward, wrap, false);
                    s.remember_search(&query);
                }
            }
            Ok(_) => { let st = s.inner.borrow(); set_status(&st, "Enter a search value"); }
            Err(err) => { let st = s.inner.borrow(); set_status(&st, &err); }
        }
    });
    window.add_action(&act_find_prev);

    let act_bookmark_toggle = gio::SimpleAction::new("bookmark-toggle", None);
    let s = app_state.clone();
    act_bookmark_toggle.connect_activate(move |_, _| s.toggle_bookmark());
    window.add_action(&act_bookmark_toggle);

    let act_bookmark_next = gio::SimpleAction::new("bookmark-next", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_bookmark_next.connect_activate(move |_, _| s.goto_bookmark(SearchDirection::Forward, &g));
    window.add_action(&act_bookmark_next);

    let act_bookmark_prev = gio::SimpleAction::new("bookmark-prev", None);
    let s = app_state.clone();
    let g = grid.clone();
    act_bookmark_prev.connect_activate(move |_, _| s.goto_bookmark(SearchDirection::Backward, &g));
    window.add_action(&act_bookmark_prev);

    let act_bookmark_clear = gio::SimpleAction::new("bookmark-clear", None);
    let s = app_state.clone();
    act_bookmark_clear.connect_activate(move |_, _| s.clear_bookmarks());
    window.add_action(&act_bookmark_clear);

    let act_about = gio::SimpleAction::new("about", None);
    let w = window.clone();
    act_about.connect_activate(move |_, _| {
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&w)
            .modal(true)
            .message_type(gtk::MessageType::Info)
            .buttons(gtk::ButtonsType::Close)
            .text("HexForge")
            .secondary_text("A fast Linux hex editor. Overwrite-only v1.")
            .build();
        dialog.connect_response(|d, _| d.close());
        dialog.present();
    });
    window.add_action(&act_about);

    let act_settings = gio::SimpleAction::new("settings", None);
    let w = window.clone();
    let s = app_state.clone();
    act_settings.connect_activate(move |_, _| {
        show_settings_dialog(&w, s.clone());
    });
    window.add_action(&act_settings);

    let act_plugin_commands = gio::SimpleAction::new("plugin-commands", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_plugin_commands.connect_activate(move |_, _| {
        show_plugin_commands_dialog(&w, s.clone(), g.clone());
    });
    window.add_action(&act_plugin_commands);

    let act_plugin_transform = gio::SimpleAction::new("plugin-transform", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_plugin_transform.connect_activate(move |_, _| {
        show_plugin_transform_dialog(&w, s.clone(), g.clone());
    });
    window.add_action(&act_plugin_transform);

    let act_plugin_analyze = gio::SimpleAction::new("plugin-analyze", None);
    let w = window.clone();
    let s = app_state.clone();
    let g = grid.clone();
    act_plugin_analyze.connect_activate(move |_, _| {
        show_plugin_analyze_dialog(&w, s.clone(), g.clone());
    });
    window.add_action(&act_plugin_analyze);

    // Copy/Paste actions on the grid widget so right-click menu and shortcuts resolve.
    let act_copy = gio::SimpleAction::new("copy", None);
    let s = app_state.clone();
    let gw = grid.widget.clone();
    act_copy.connect_activate(move |_, _| {
        match s.copy_selection_to_clipboard(&gw) {
            Ok(n) => { let st = s.inner.borrow(); set_status(&st, &format!("Copied {n} byte(s) as hex")); }
            Err(err) => { let st = s.inner.borrow(); set_status(&st, &format!("Copy failed: {err}")); }
        }
    });
    let action_group = gio::SimpleActionGroup::new();
    action_group.add_action(&act_copy);

    let act_paste = gio::SimpleAction::new("paste", None);
    let s = app_state.clone();
    let g = grid.clone();
    let gw2 = grid.widget.clone();
    act_paste.connect_activate(move |_, _| {
        let app_for_paste = s.clone();
        let grid = g.clone();
        let clipboard = gw2.clipboard();
        clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
            match result {
                Ok(Some(text)) => {
                    if let Err(err) = app_for_paste.paste_hex_overwrite(text.as_str(), &grid) {
                        let st = app_for_paste.inner.borrow();
                        set_status(&st, &format!("Paste failed: {err}"));
                    }
                }
                Ok(None) => { let st = app_for_paste.inner.borrow(); set_status(&st, "Clipboard is empty"); }
                Err(err) => { let st = app_for_paste.inner.borrow(); set_status(&st, &format!("Paste failed: {err}")); }
            }
        });
    });
    action_group.add_action(&act_paste);
    grid.widget.insert_action_group("hex", Some(&action_group));

    root.prepend(&menu_bar);

    if let Some(app) = window.application() {
        app.set_accels_for_action("win.open", &["<Primary>o"]);
        app.set_accels_for_action("win.save", &["<Primary>s"]);
        app.set_accels_for_action("win.quit", &["<Primary>q"]);
        app.set_accels_for_action("win.undo", &["<Primary>z"]);
        app.set_accels_for_action("win.redo", &["<Primary>y", "<Primary><Shift>z"]);
        app.set_accels_for_action("win.find", &["<Primary>f"]);
        app.set_accels_for_action("win.goto", &["<Primary>g"]);
        app.set_accels_for_action("win.find-next", &["F3"]);
        app.set_accels_for_action("win.find-prev", &["<Shift>F3"]);
        app.set_accels_for_action("win.bookmark-toggle", &["<Primary>b"]);
        app.set_accels_for_action("win.bookmark-next", &["F2"]);
        app.set_accels_for_action("win.bookmark-prev", &["<Shift>F2"]);
        app.set_accels_for_action("win.settings", &["<Primary>comma"]);
    }

    if let Some(path) = initial_file {
        if let Err(error) = app_state.open_path(path, &grid) {
            let state = app_state.inner.borrow();
            set_status(&state, &format!("Open failed: {error}"));
        }
    }
    app_state.refresh_inspector();

    grid.widget.grab_focus();
    root.upcast()
}

fn show_plugin_commands_dialog(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let plugins = app_state.inner.borrow().plugin_manager.enabled_with_capability("commands");
    if plugins.is_empty() {
        let st = app_state.inner.borrow();
        set_status(&st, "No command-capable plugin enabled");
        return;
    }
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Plugin Commands")
        .build();
    dialog.add_button("Close", ResponseType::Close);
    dialog.add_button("Run", ResponseType::Ok);
    dialog.set_default_width(520);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let info = Label::new(Some("Select a plugin command. The command receives the current file, caret, and selection."));
    info.set_halign(Align::Start);
    info.set_wrap(true);
    content.append(&info);

    let combo = gtk::ComboBoxText::new();
    content.append(&combo);

    let arg_label = Label::new(Some("Argument (optional, passed as `arg`):"));
    arg_label.set_halign(Align::Start);
    content.append(&arg_label);
    let arg_entry = Entry::builder().placeholder_text("argument").build();
    content.append(&arg_entry);

    let status_label = Label::new(Some("Loading commands…"));
    status_label.set_halign(Align::Start);
    status_label.add_css_class("dim-label");
    content.append(&status_label);

    // Load commands async.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<(PluginHandle, plugin::PluginCommandInfo)>>();
    let plugins_for_thread = plugins.clone();
    thread::spawn(move || {
        let mut items = Vec::new();
        for p in plugins_for_thread {
            match p.list_commands() {
                Ok(cmds) => {
                    for c in cmds {
                        items.push((p.clone(), c));
                    }
                }
                Err(_) => {
                    // Fallback: expose a generic invoke entry.
                    items.push((p.clone(), plugin::PluginCommandInfo {
                        id: "default".to_string(),
                        name: format!("{} (default)", p.manifest.name),
                        description: "Invoke plugin default command".to_string(),
                    }));
                }
            }
        }
        let _ = tx.send(items);
    });

    let combo_clone = combo.clone();
    let status_clone = status_label.clone();
    let items_cell: Rc<RefCell<Vec<(PluginHandle, plugin::PluginCommandInfo)>>> = Rc::new(RefCell::new(Vec::new()));
    let items_for_poll = items_cell.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
        match rx.try_recv() {
            Ok(items) => {
                if items.is_empty() {
                    status_clone.set_text("No commands reported by enabled plugins.");
                } else {
                    for (p, cmd) in &items {
                        let label = format!("{} — {} ({})", p.manifest.name, cmd.name, cmd.id);
                        combo_clone.append_text(&label);
                    }
                    combo_clone.set_active(Some(0));
                    status_clone.set_text(&format!("{} command(s) available.", items.len()));
                }
                *items_for_poll.borrow_mut() = items;
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                status_clone.set_text("Failed to load plugin commands.");
                glib::ControlFlow::Break
            }
        }
    });

    let app = app_state.clone();
    let grid_clone = grid.clone();
    let items_for_run = items_cell.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            let idx = combo.active().map(|i| i as usize);
            let arg = {
                let t = arg_entry.text().to_string();
                if t.is_empty() { None } else { Some(t) }
            };
            if let Some(idx) = idx {
                let items = items_for_run.borrow();
                if let Some((plugin, cmd)) = items.get(idx) {
                    app.run_plugin_command(plugin.clone(), cmd.id.clone(), arg, &grid_clone);
                }
            }
        }
        d.close();
    });
    dialog.present();
}

fn show_plugin_transform_dialog(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let plugins = app_state.inner.borrow().plugin_manager.enabled_with_capability("transform");
    if plugins.is_empty() {
        let st = app_state.inner.borrow();
        set_status(&st, "No transform-capable plugin enabled");
        return;
    }
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Transform Selection (Plugin)")
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Run", ResponseType::Ok);
    dialog.set_default_width(460);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let info = Label::new(Some("Select a plugin to transform the current selection (or caret byte). The plugin returns replacement bytes of the same length."));
    info.set_halign(Align::Start);
    info.set_wrap(true);
    content.append(&info);
    let combo = gtk::ComboBoxText::new();
    for p in &plugins {
        combo.append_text(&format!("{} ({})", p.manifest.name, p.manifest.id));
    }
    combo.set_active(Some(0));
    content.append(&combo);

    let app = app_state.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            if let Some(idx) = combo.active().map(|i| i as usize) {
                if let Some(plugin) = plugins.get(idx) {
                    app.run_plugin_transform(plugin.clone(), &grid);
                }
            }
        }
        d.close();
    });
    dialog.present();
}

fn show_plugin_analyze_dialog(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let plugins = app_state.inner.borrow().plugin_manager.enabled_with_capability("analyze");
    if plugins.is_empty() {
        let st = app_state.inner.borrow();
        set_status(&st, "No analyzer-capable plugin enabled");
        return;
    }
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Analyze with Plugin")
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Run", ResponseType::Ok);
    dialog.set_default_width(460);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let info = Label::new(Some("Select a plugin to analyze the current selection (or the whole file). Results may add annotations/bookmarks."));
    info.set_halign(Align::Start);
    info.set_wrap(true);
    content.append(&info);
    let combo = gtk::ComboBoxText::new();
    for p in &plugins {
        combo.append_text(&format!("{} ({})", p.manifest.name, p.manifest.id));
    }
    combo.set_active(Some(0));
    content.append(&combo);

    let app = app_state.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            if let Some(idx) = combo.active().map(|i| i as usize) {
                if let Some(plugin) = plugins.get(idx) {
                    app.run_plugin_analyze(plugin.clone(), &grid);
                }
            }
        }
        d.close();
    });
    dialog.present();
}

fn prompt_set_comment(window: &ApplicationWindow, app_state: AppState, grid: HexGrid) {
    let (caret, file_len, has_plugin, existing, path, plugins) = {
        let state = app_state.inner.borrow();
        (
            state.caret,
            state.file_len,
            state.plugin_manager.has_enabled_annotation_plugin(),
            state.plugin_annotations.get(&state.caret).cloned().unwrap_or_default(),
            state.path.clone(),
            state.plugin_manager.enabled_with_capability("annotations"),
        )
    };
    if file_len == 0 {
        let state = app_state.inner.borrow();
        set_status(&state, "Open a file before adding comments");
        return;
    }
    if !has_plugin || plugins.is_empty() {
        let state = app_state.inner.borrow();
        set_status(&state, "No annotation plugin enabled (enable Comments plugin in Settings → Plugins)");
        return;
    }

    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Set Comment")
        .build();
    dialog.add_button("Cancel", ResponseType::Cancel);
    dialog.add_button("Save", ResponseType::Ok);
    dialog.set_default_response(ResponseType::Ok);
    dialog.set_default_width(420);
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let label = Label::new(Some(&format!("Comment for offset 0x{caret:X} ({}):", caret)));
    label.set_halign(Align::Start);
    let entry = Entry::builder()
        .text(&existing)
        .placeholder_text("Comment text (empty to delete)")
        .activates_default(true)
        .build();
    content.append(&label);
    content.append(&entry);

    let app = app_state.clone();
    dialog.connect_response(move |d, response| {
        if response == ResponseType::Ok {
            let comment = entry.text().to_string();
            let (tx, rx) = std::sync::mpsc::channel::<Result<PluginInvocationResult, String>>();
            let plugins = plugins.clone();
            let path = path.clone();
            let comment_for_thread = comment.clone();
            thread::spawn(move || {
                let mut last = Err("no annotation plugin handled the request".to_string());
                for p in plugins {
                    last = p.set_annotation(path.as_deref(), caret, &comment_for_thread);
                    if last.is_ok() {
                        break;
                    }
                }
                let _ = tx.send(last);
            });
            let app2 = app.clone();
            let grid2 = grid.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
                match rx.try_recv() {
                    Ok(Ok(result)) => {
                        {
                            let mut st = app2.inner.borrow_mut();
                            if comment.is_empty() {
                                st.plugin_annotations.remove(&caret);
                            } else {
                                st.plugin_annotations.insert(caret, comment.clone());
                            }
                            set_status(&st, &if result.message.is_empty() {
                                if comment.is_empty() { format!("Comment removed at 0x{caret:X}") }
                                else { format!("Comment set at 0x{caret:X}") }
                            } else {
                                result.message.clone()
                            });
                        }
                        grid2.queue_draw();
                        app2.refresh_plugin_annotations(&grid2);
                        app2.refresh_inspector();
                        glib::ControlFlow::Break
                    }
                    Ok(Err(err)) => {
                        let st = app2.inner.borrow();
                        set_status(&st, &format!("Comment failed: {err}"));
                        glib::ControlFlow::Break
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                }
            });
        }
        d.close();
    });
    dialog.present();
}

fn show_settings_dialog(window: &ApplicationWindow, app_state: AppState) {
    let dialog = gtk::Dialog::builder()
        .transient_for(window)
        .modal(true)
        .title("Settings")
        .build();
    dialog.add_button("Close", ResponseType::Close);
    dialog.set_default_width(620);
    dialog.set_default_height(460);

    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let notebook = gtk::Notebook::new();
    notebook.set_vexpand(true);

    // --- General tab ---
    let general_box = GtkBox::new(Orientation::Vertical, 8);
    general_box.set_margin_top(12);
    general_box.set_margin_bottom(12);
    general_box.set_margin_start(12);
    general_box.set_margin_end(12);

    let settings = app_state.inner.borrow().settings.clone();

    let general_heading = Label::new(Some("General"));
    general_heading.set_halign(Align::Start);
    general_heading.add_css_class("heading");
    general_box.append(&general_heading);

    let backup_check = gtk::CheckButton::with_label("Automatically copy a backup to .bak before saving");
    backup_check.set_active(settings.backup_on_save);
    let edit_default_check = gtk::CheckButton::with_label("Open with Edit Mode activated by default");
    edit_default_check.set_active(settings.edit_mode_by_default);
    general_box.append(&backup_check);
    general_box.append(&edit_default_check);

    let s_backup = app_state.clone();
    backup_check.connect_toggled(move |check| {
        let mut st = s_backup.inner.borrow_mut();
        st.settings.backup_on_save = check.is_active();
        let _ = st.settings.save();
    });
    let s_default = app_state.clone();
    edit_default_check.connect_toggled(move |check| {
        let mut st = s_default.inner.borrow_mut();
        st.settings.edit_mode_by_default = check.is_active();
        let _ = st.settings.save();
    });

    notebook.append_page(&general_box, Some(&Label::new(Some("General"))));

    // --- Plugins tab ---
    let plugins_box = GtkBox::new(Orientation::Vertical, 8);
    plugins_box.set_margin_top(12);
    plugins_box.set_margin_bottom(12);
    plugins_box.set_margin_start(12);
    plugins_box.set_margin_end(12);

    let plugins_heading = Label::new(Some("Plugins"));
    plugins_heading.set_halign(Align::Start);
    plugins_heading.add_css_class("heading");
    plugins_box.append(&plugins_heading);

    let plugins_help = Label::new(Some(
        "Plugins are discovered from $XDG_DATA_HOME/hexforge/plugins/<name>/plugin.toml (or ~/.local/share/hexforge/plugins),\n\
         ./plugins/<name>/plugin.toml, and HEXFORGE_PLUGIN_PATH. Each plugin is an external command that speaks JSON over stdin/stdout.",
    ));
    plugins_help.set_halign(Align::Start);
    plugins_help.set_xalign(0.0);
    plugins_help.set_wrap(true);
    plugins_help.add_css_class("dim-label");
    plugins_box.append(&plugins_help);

    let plugins_list = gtk::ListBox::new();
    plugins_list.set_selection_mode(gtk::SelectionMode::None);
    plugins_list.set_vexpand(true);

    let plugins_state = app_state.clone();
    let plugins_list_clone = plugins_list.clone();
    let rebuild_plugins = move || {
        while let Some(child) = plugins_list_clone.first_child() {
            plugins_list_clone.remove(&child);
        }
        let (plugins, disabled) = {
            let st = plugins_state.inner.borrow();
            (st.plugin_manager.plugins.clone(), st.settings.disabled_plugins.clone())
        };
        if plugins.is_empty() {
            let empty = Label::new(Some(
                "No plugins discovered.\n\nInstall a plugin directory containing plugin.toml, or place one under ./plugins/.",
            ));
            empty.set_halign(Align::Start);
            empty.set_xalign(0.0);
            empty.set_margin_top(8);
            empty.set_margin_bottom(8);
            empty.set_margin_start(8);
            empty.set_margin_end(8);
            plugins_list_clone.append(&empty);
        } else {
            for p in plugins {
                let row = GtkBox::new(Orientation::Horizontal, 10);
                row.set_margin_top(6);
                row.set_margin_bottom(6);
                row.set_margin_start(6);
                row.set_margin_end(6);

                let enabled = !disabled.iter().any(|d| d == &p.manifest.id);
                let check = gtk::CheckButton::new();
                check.set_active(enabled);
                check.set_valign(Align::Start);

                let text_box = GtkBox::new(Orientation::Vertical, 2);
                let title = Label::new(Some(&format!("{} ({}) v{}", p.manifest.name, p.manifest.id, p.manifest.version)));
                title.set_halign(Align::Start);
                title.set_xalign(0.0);
                title.add_css_class("heading");
                let caps = if p.manifest.capabilities.is_empty() { "(no capabilities)".to_string() } else { p.manifest.capabilities.join(", ") };
                let desc = format!(
                    "{}\nCapabilities: {}\nPath: {}",
                    if p.manifest.description.is_empty() { "(no description)" } else { &p.manifest.description },
                    caps,
                    p.manifest.manifest_path.display()
                );
                let detail = Label::new(Some(&desc));
                detail.set_halign(Align::Start);
                detail.set_xalign(0.0);
                detail.set_wrap(true);
                detail.add_css_class("dim-label");
                text_box.append(&title);
                text_box.append(&detail);
                text_box.set_hexpand(true);

                let s_toggle = plugins_state.clone();
                let pid = p.manifest.id.clone();
                check.connect_toggled(move |check| {
                    let enabled = check.is_active();
                    let mut st = s_toggle.inner.borrow_mut();
                    st.plugin_manager.set_enabled(&pid, enabled);
                    st.settings.disabled_plugins.retain(|d| d != &pid);
                    if !enabled {
                        st.settings.disabled_plugins.push(pid.clone());
                        st.settings.disabled_plugins.sort();
                        st.settings.disabled_plugins.dedup();
                    }
                    let _ = st.settings.save();
                    // Clear cached plugin-derived view data; it will refresh on next use.
                    st.plugin_annotations.clear();
                    st.plugin_inspector_fields.clear();
                });

                row.append(&check);
                row.append(&text_box);
                plugins_list_clone.append(&row);
            }
        }
    };
    rebuild_plugins();

    let plugins_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .min_content_height(260)
        .child(&plugins_list)
        .vexpand(true)
        .build();
    plugins_box.append(&plugins_scroll);

    let reload_button = Button::with_label("Reload plugins");
    reload_button.set_halign(Align::Start);
    let s_reload = app_state.clone();
    let rebuild_for_reload = {
        let plugins_state = app_state.clone();
        let plugins_list_clone = plugins_list.clone();
        move || {
            while let Some(child) = plugins_list_clone.first_child() {
                plugins_list_clone.remove(&child);
            }
            let (plugins, disabled) = {
                let st = plugins_state.inner.borrow();
                (st.plugin_manager.plugins.clone(), st.settings.disabled_plugins.clone())
            };
            if plugins.is_empty() {
                let empty = Label::new(Some("No plugins discovered.\n\nInstall a plugin directory containing plugin.toml, or place one under ./plugins/."));
                empty.set_halign(Align::Start);
                empty.set_xalign(0.0);
                empty.set_margin_top(8);
                empty.set_margin_bottom(8);
                empty.set_margin_start(8);
                empty.set_margin_end(8);
                plugins_list_clone.append(&empty);
            } else {
                for p in plugins {
                    let row = GtkBox::new(Orientation::Horizontal, 10);
                    row.set_margin_top(6);
                    row.set_margin_bottom(6);
                    row.set_margin_start(6);
                    row.set_margin_end(6);
                    let enabled = !disabled.iter().any(|d| d == &p.manifest.id);
                    let check = gtk::CheckButton::new();
                    check.set_active(enabled);
                    check.set_valign(Align::Start);
                    let text_box = GtkBox::new(Orientation::Vertical, 2);
                    let title = Label::new(Some(&format!("{} ({}) v{}", p.manifest.name, p.manifest.id, p.manifest.version)));
                    title.set_halign(Align::Start);
                    title.set_xalign(0.0);
                    title.add_css_class("heading");
                    let caps = if p.manifest.capabilities.is_empty() { "(no capabilities)".to_string() } else { p.manifest.capabilities.join(", ") };
                    let desc = format!(
                        "{}\nCapabilities: {}\nPath: {}",
                        if p.manifest.description.is_empty() { "(no description)" } else { &p.manifest.description },
                        caps,
                        p.manifest.manifest_path.display()
                    );
                    let detail = Label::new(Some(&desc));
                    detail.set_halign(Align::Start);
                    detail.set_xalign(0.0);
                    detail.set_wrap(true);
                    detail.add_css_class("dim-label");
                    text_box.append(&title);
                    text_box.append(&detail);
                    text_box.set_hexpand(true);
                    let s_toggle = plugins_state.clone();
                    let pid = p.manifest.id.clone();
                    check.connect_toggled(move |check| {
                        let enabled = check.is_active();
                        let mut st = s_toggle.inner.borrow_mut();
                        st.plugin_manager.set_enabled(&pid, enabled);
                        st.settings.disabled_plugins.retain(|d| d != &pid);
                        if !enabled {
                            st.settings.disabled_plugins.push(pid.clone());
                            st.settings.disabled_plugins.sort();
                            st.settings.disabled_plugins.dedup();
                        }
                        let _ = st.settings.save();
                        st.plugin_annotations.clear();
                        st.plugin_inspector_fields.clear();
                    });
                    row.append(&check);
                    row.append(&text_box);
                    plugins_list_clone.append(&row);
                }
            }
        }
    };
    reload_button.connect_clicked(move |_| {
        {
            let mut st = s_reload.inner.borrow_mut();
            let plugin_settings = PluginSettings {
                disabled: st.settings.disabled_plugins.clone(),
            };
            st.plugin_manager = PluginManager::discover(&plugin_settings);
            st.plugin_annotations.clear();
            st.plugin_inspector_fields.clear();
        }
        rebuild_for_reload();
    });
    plugins_box.append(&reload_button);

    notebook.append_page(&plugins_box, Some(&Label::new(Some("Plugins"))));

    // --- Keybindings tab ---
    let keys_box = GtkBox::new(Orientation::Vertical, 8);
    keys_box.set_margin_top(12);
    keys_box.set_margin_bottom(12);
    keys_box.set_margin_start(12);
    keys_box.set_margin_end(12);
    let keys_heading = Label::new(Some("Keybindings"));
    keys_heading.set_halign(Align::Start);
    keys_heading.add_css_class("heading");
    keys_box.append(&keys_heading);

    let keys_list = gtk::ListBox::new();
    keys_list.set_selection_mode(gtk::SelectionMode::None);
    for (key, action) in KEYBINDINGS {
        let row = GtkBox::new(Orientation::Horizontal, 12);
        row.set_margin_top(4);
        row.set_margin_bottom(4);
        row.set_margin_start(6);
        row.set_margin_end(6);
        let key_label = Label::new(Some(key));
        key_label.set_halign(Align::Start);
        key_label.set_width_chars(28);
        key_label.set_xalign(0.0);
        key_label.add_css_class("monospace");
        let action_label = Label::new(Some(action));
        action_label.set_halign(Align::Start);
        action_label.set_hexpand(true);
        action_label.set_xalign(0.0);
        row.append(&key_label);
        row.append(&action_label);
        keys_list.append(&row);
    }
    let keys_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .min_content_height(260)
        .child(&keys_list)
        .vexpand(true)
        .build();
    keys_box.append(&keys_scroll);
    notebook.append_page(&keys_box, Some(&Label::new(Some("Keybindings"))));

    content.append(&notebook);

    dialog.connect_response(|d, _| d.close());
    dialog.present();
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

#[cfg(test)]
mod m4_search_tests {
    use super::*;

    #[test]
    fn forward_backward_wrap_and_wildcard_offsets() {
        let data = b"AB--AB--AC";
        let pattern = SearchPattern::Bytes(vec![Some(b'A'), Some(b'B')]);
        assert_eq!(
            locate_pattern_in_bytes(data, &pattern, 0, SearchDirection::Forward, false),
            Some((4, false))
        );
        assert_eq!(
            locate_pattern_in_bytes(data, &pattern, 5, SearchDirection::Backward, false),
            Some((4, false))
        );
        assert_eq!(
            locate_pattern_in_bytes(data, &pattern, 8, SearchDirection::Forward, true),
            Some((0, true))
        );
        let wildcard = SearchPattern::Bytes(vec![Some(b'A'), None]);
        assert_eq!(
            locate_pattern_in_bytes(data, &wildcard, 7, SearchDirection::Forward, false),
            Some((8, false))
        );
    }
}

fn search_mode_from_combo(combo: &Option<gtk::ComboBoxText>) -> SearchMode {
    match combo
        .as_ref()
        .and_then(|c| c.active_id())
        .as_deref()
    {
        Some("text") => SearchMode::Text,
        _ => SearchMode::Hex,
    }
}

fn parse_search_pattern_for_mode(text: &str, mode: SearchMode) -> Result<SearchPattern, String> {
    match mode {
        SearchMode::Hex => parse_search_pattern(text),
        SearchMode::Text => {
            if text.is_empty() {
                return Err("Enter text to search".into());
            }
            Ok(SearchPattern::Ascii(text.as_bytes().to_vec()))
        }
    }
}

fn parse_search_pattern(text: &str) -> Result<SearchPattern, String> {
    let text = text.trim();
    if let Some(ascii) = text
        .strip_prefix("ascii:")
        .or_else(|| text.strip_prefix("ASCII:"))
    {
        if ascii.is_empty() {
            return Err("ASCII search text cannot be empty".into());
        }
        return Ok(SearchPattern::Ascii(ascii.as_bytes().to_vec()));
    }
    let tokens: Vec<_> = text
        .split(|c: char| c.is_whitespace() || c == '_')
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return Err("Enter bytes like 48 65, or use ascii:text".into());
    }
    let mut bytes = Vec::with_capacity(tokens.len());
    for token in tokens {
        if token == "??" || token == "**" {
            bytes.push(None);
        } else if token.len() >= 2
            && token.len() % 2 == 0
            && token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            // Hex digits may be written compactly (`58F5`) or split by spaces
            // and underscores (`58 F5`); both must yield the same byte run.
            for pair in token.as_bytes().chunks_exact(2) {
                let pair = std::str::from_utf8(pair).map_err(|_| "Invalid hex byte".to_string())?;
                bytes.push(Some(
                    u8::from_str_radix(pair, 16).map_err(|_| "Invalid hex byte".to_string())?,
                ));
            }
        } else {
            return Err(format!(
                "Invalid byte token '{token}'; use hex pairs like 58F5, `58 F5`, or ??"
            ));
        }
    }
    Ok(SearchPattern::Bytes(bytes))
}

#[cfg(test)]
fn matches_at(hay: &[u8], at: usize, pattern: &[Option<u8>]) -> bool {
    at.checked_add(pattern.len())
        .is_some_and(|end| end <= hay.len())
        && pattern
            .iter()
            .enumerate()
            .all(|(i, byte)| byte.is_none_or(|b| hay[at + i] == b))
}

#[cfg(test)]
mod feature_tests {
    use super::*;

    #[test]
    fn search_mode_text_treats_input_as_ascii() {
        assert_eq!(
            parse_search_pattern_for_mode("Hello", SearchMode::Text).unwrap(),
            SearchPattern::Ascii(b"Hello".to_vec())
        );
        // In text mode, "48 65" is searched as literal text, not hex bytes.
        assert_eq!(
            parse_search_pattern_for_mode("48 65", SearchMode::Text).unwrap(),
            SearchPattern::Ascii(b"48 65".to_vec())
        );
        assert!(parse_search_pattern_for_mode("", SearchMode::Text).is_err());
    }

    #[test]
    fn search_mode_hex_keeps_hex_parsing() {
        assert_eq!(
            parse_search_pattern_for_mode("48 65", SearchMode::Hex).unwrap(),
            SearchPattern::Bytes(vec![Some(0x48), Some(0x65)])
        );
    }

    #[test]
    fn hex_bytes_round_trip_for_copy_paste() {
        let bytes = vec![0x00u8, 0x48, 0xFF, 0x0A];
        let text = format_hex_bytes(&bytes);
        assert_eq!(text, "00 48 FF 0A");
        assert_eq!(parse_hex_bytes(&text).unwrap(), bytes);
        assert_eq!(parse_hex_bytes("0048ff0a").unwrap(), bytes);
        assert_eq!(parse_hex_bytes("0x00 48 FF 0A").unwrap(), bytes);
        assert!(parse_hex_bytes("GG").is_err());
        assert!(parse_hex_bytes("").is_err());
    }
}

#[cfg(test)]
mod search_parser_tests {
    use super::*;

    #[test]
    fn parses_hex_wildcards_and_ascii() {
        assert_eq!(
            parse_search_pattern("48 65 ??_6C"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x48),
                Some(0x65),
                None,
                Some(0x6c)
            ]))
        );
        assert_eq!(
            parse_search_pattern("ascii:Hello"),
            Ok(SearchPattern::Ascii(b"Hello".to_vec()))
        );
        assert!(parse_search_pattern("4").is_err());
        assert!(parse_search_pattern("gg").is_err());
        assert!(parse_search_pattern("ascii:").is_err());
    }

    // BUG-1: a contiguous even-length hex run is a byte sequence, not an
    // invalid token. Spaces between bytes stay optional.
    #[test]
    fn parses_compact_hex_runs_as_byte_pairs() {
        assert_eq!(
            parse_search_pattern("58F5"),
            Ok(SearchPattern::Bytes(vec![Some(0x58), Some(0xf5)]))
        );
        assert_eq!(
            parse_search_pattern("58F590"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                Some(0x90)
            ]))
        );
        assert_eq!(
            parse_search_pattern("58F5 90"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                Some(0x90)
            ]))
        );
        assert_eq!(
            parse_search_pattern("58f5_90"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                Some(0x90)
            ]))
        );
        // Wildcard tokens stay whole-token wildcards.
        assert_eq!(
            parse_search_pattern("58F5 ?? **"),
            Ok(SearchPattern::Bytes(vec![
                Some(0x58),
                Some(0xf5),
                None,
                None
            ]))
        );
        // Odd-length and non-hex runs remain errors.
        assert!(parse_search_pattern("58F").is_err());
        assert!(parse_search_pattern("58F5G").is_err());
        assert!(parse_search_pattern("F").is_err());
    }

    #[test]
    fn wildcard_matcher_checks_bounds_and_literals() {
        let p = [Some(b'a'), None, Some(b'c')];
        assert!(matches_at(b"abc", 0, &p));
        assert!(!matches_at(
            b"axc",
            0,
            &[Some(b'a'), Some(b'b'), Some(b'c')]
        ));
        assert!(!matches_at(b"ab", 0, &p));
    }
}

#[cfg(test)]
mod render_geometry_tests {
    use super::*;

    // Headless guard for the highlight coordinate space: glyphs are laid out
    // with their top at `row_top`, so the highlight band must stay inside
    // [row_top, row_top + ROW_HEIGHT] instead of drifting one line up.
    #[test]
    fn highlight_band_stays_inside_the_row_it_marks() {
        let row_top = TOP_PAD + ROW_HEIGHT * 2.0;
        let (band_top, band_height) = row_highlight_band(row_top);
        assert!(band_top >= row_top, "band starts above its row");
        assert!(
            band_top + band_height <= row_top + ROW_HEIGHT,
            "band spills into the next row"
        );
        assert!(band_height >= ROW_HEIGHT / 2.0, "band too small to see");
    }

    // BUG-2: the fixed 25px cell width drifted from the real glyph advance, so
    // the separator space between bytes became selectable and the selection box
    // no longer matched the two hex digits. Hit testing and highlight geometry
    // must be derived from the measured advance.
    #[test]
    fn hex_hit_rejects_separator_and_maps_nibbles() {
        let m = GridMetrics::from_advance(6.0); // 2 digits = 12px, stride = 18px
        assert_eq!(m.hex_hit(0.0), Some((0, true)));
        assert_eq!(m.hex_hit(5.9), Some((0, true)));
        assert_eq!(m.hex_hit(6.0), Some((0, false)));
        assert_eq!(m.hex_hit(11.9), Some((0, false)));
        // The separator space after "HH" is not part of either byte.
        assert_eq!(m.hex_hit(12.0), None);
        assert_eq!(m.hex_hit(17.9), None);
        // Next byte starts at stride.
        assert_eq!(m.hex_hit(18.0), Some((1, true)));
        assert_eq!(m.hex_hit(24.0), Some((1, false)));
        // Past the last column.
        let last_start = m.byte_stride() * 15.0;
        assert_eq!(m.hex_hit(last_start), Some((15, true)));
        assert_eq!(m.hex_hit(last_start + 6.0), Some((15, false)));
        assert_eq!(m.hex_hit(last_start + 12.0), None);
        assert_eq!(m.hex_hit(m.byte_stride() * 16.0), None);
        assert_eq!(m.hex_hit(-0.1), None);
    }

    #[test]
    fn byte_box_covers_two_digits_not_separator() {
        let m = GridMetrics::from_advance(6.6);
        let byte_width = m.byte_width();
        let stride = m.byte_stride();
        assert!((byte_width - 13.2).abs() < 0.01);
        assert!((stride - 19.8).abs() < 0.01);
        // The highlight for a whole byte must cover exactly the two glyphs.
        assert!(byte_width < stride);
        // Column positions are stride-aligned, so they do not drift.
        assert!((m.byte_x(15) - 15.0 * stride).abs() < 0.01);
        assert!((m.ascii_x() - 16.0 * stride - ASCII_GAP).abs() < 0.01);
    }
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
                // Minimum is small so the window can shrink; natural is wide enough
                // for the comment column. The ScrolledWindow provides horizontal scroll.
                gtk::Orientation::Horizontal => (400, 1400, -1, -1),
                // The widget is virtual: never make its natural height depend on
                // file length. Scrolling is in row units through GtkAdjustment.
                gtk::Orientation::Vertical => (200, 480, -1, -1),
                _ => unreachable!(),
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let widget = self.obj();
            let width = widget.width().max(1) as f32;
            let height = widget.height().max(1) as f32;
            let rect = gtk::graphene::Rect::new(0.0, 0.0, width, height);
            snapshot.push_clip(&rect);
            // `style_context().color()` is the *foreground* (text) colour, and the
            // hex/ASCII glyphs below are also drawn in the foreground colour. Filling
            // the background with it made the bytes invisible. Use the theme's real
            // background colour instead so the text stays visible in light and dark.
            let bg = widget
                .style_context()
                .lookup_color("theme_bg_color")
                .unwrap_or(gtk::gdk::RGBA::new(1.0, 1.0, 1.0, 1.0));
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
                        if key == gtk::gdk::Key::semicolon
                            && !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                            && !mods.contains(gtk::gdk::ModifierType::ALT_MASK)
                        {
                            let in_ascii_edit = {
                                let st = state.inner.borrow();
                                st.edit_mode && st.caret_pane == super::CaretPane::Ascii
                            };
                            if !in_ascii_edit {
                                let grid = super::HexGrid { widget: widget.clone() };
                                if let Some(root) = widget.root() {
                                    if let Ok(window) = root.downcast::<gtk::ApplicationWindow>() {
                                        super::prompt_set_comment(&window, state.clone(), grid);
                                        return glib::Propagation::Stop;
                                    }
                                }
                            }
                        }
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
            click.connect_pressed(move |gesture, _, x, y| {
                if let Some(widget) = weak.upgrade() {
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        let shift = gesture
                            .current_event_state()
                            .contains(gtk::gdk::ModifierType::SHIFT_MASK);
                        super::handle_click(&state, &widget, x as f32, y as f32, shift);
                    }
                }
            });
            widget.add_controller(click);

            // Right-click context menu (Copy/Paste) for feature 3.
            let right_click = gtk::GestureClick::new();
            right_click.set_button(3);
            let weak_menu = widget.downgrade();
            right_click.connect_pressed(move |_gesture, _, x, y| {
                if let Some(widget) = weak_menu.upgrade() {
                    let state = widget.imp().app_state.borrow().as_ref().cloned();
                    if let Some(state) = state {
                        super::handle_click(&state, &widget, x as f32, y as f32, false);
                        let menu = gio::Menu::new();
                        let edit_menu = gio::Menu::new();
                        edit_menu.append(Some("Copy"), Some("hex.copy"));
                        edit_menu.append(Some("Paste"), Some("hex.paste"));
                        menu.append_section(None, &edit_menu);
                        let pop = gtk::PopoverMenu::from_model(Some(&menu));
                        pop.set_parent(&widget);
                        pop.set_has_arrow(false);
                        pop.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                        pop.popup();
                    }
                }
            });
            widget.add_controller(right_click);
            widget
        }
    }
}

glib::wrapper! {
    pub struct HexGridWidget(ObjectSubclass<imp::HexGridWidget>) @extends Widget, @implements gtk::Buildable, gtk::ConstraintTarget;
}

/// Horizontal geometry of the hex and ASCII columns, measured from the font the
/// grid actually draws with. The glyph advance is not an integer, so a
/// hard-coded cell width drifts across the row: by the last column the
/// selection box no longer sits on its byte and the space between byte pairs
/// becomes selectable. Every hit test and every horizontal highlight rect must
/// go through this struct.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GridMetrics {
    advance: f32,
}

impl GridMetrics {
    /// Each byte is drawn as `HH` followed by one separator space.
    const BYTE_CHARS: f32 = 3.0;

    fn from_advance(advance: f32) -> Self {
        Self { advance }
    }

    fn char_width(self) -> f32 {
        self.advance
    }

    fn byte_stride(self) -> f32 {
        self.advance * Self::BYTE_CHARS
    }

    /// Width of the two hex digits that make up one byte, excluding the
    /// separator space after them.
    fn byte_width(self) -> f32 {
        self.advance * 2.0
    }

    fn byte_x(self, column: usize) -> f32 {
        column as f32 * self.byte_stride()
    }

    /// Offset of the ASCII column from the first hex digit.
    fn ascii_x(self) -> f32 {
        self.byte_stride() * BYTES_PER_ROW as f32 + ASCII_GAP
    }

    /// Maps an x offset from the first hex digit to `(column, high_nibble)`.
    /// The separator space between bytes is not part of a cell and maps to
    /// `None` instead of selecting the neighbouring byte.
    fn hex_hit(self, x: f32) -> Option<(usize, bool)> {
        if x < 0.0 {
            return None;
        }
        let column = (x / self.byte_stride()).floor() as usize;
        if column >= BYTES_PER_ROW {
            return None;
        }
        let offset = x - self.byte_x(column);
        if offset < self.char_width() {
            Some((column, true))
        } else if offset < self.byte_width() {
            Some((column, false))
        } else {
            None
        }
    }

    /// Maps an x offset from the first ASCII character to its column.
    fn ascii_hit(self, x: f32) -> Option<usize> {
        let x = x - self.ascii_x();
        if x < 0.0 {
            return None;
        }
        let column = (x / self.char_width()).floor() as usize;
        (column < BYTES_PER_ROW).then_some(column)
    }
}

fn mono_font_description() -> pango::FontDescription {
    pango::FontDescription::from_string(MONO_FONT)
}

/// Measures the monospace advance with the same font `snapshot_hex_grid` draws
/// with, so hit testing, boxes, and glyphs share one coordinate space.
fn grid_metrics(widget: &HexGridWidget) -> GridMetrics {
    let layout = widget.create_pango_layout(None);
    layout.set_font_description(Some(&mono_font_description()));
    layout.set_text("0000000000000000");
    let (_, logical) = layout.extents();
    GridMetrics::from_advance(
        logical.width() as f32 / pango::SCALE as f32 / BYTES_PER_ROW as f32,
    )
}

fn handle_click(app: &AppState, widget: &HexGridWidget, x: f32, y: f32, shift: bool) {
    let mut state = app.inner.borrow_mut();
    if state.file_len == 0 || y < TOP_PAD + ROW_HEIGHT {
        return;
    }
    let visible_row = ((y - TOP_PAD - ROW_HEIGHT * 2.0).max(0.0) / ROW_HEIGHT).floor() as u64;
    let row = state.top_row.saturating_add(visible_row);
    let metrics = grid_metrics(widget);
    let x = x - LEFT_PAD - GUTTER_WIDTH;
    let (column, nibble_high, pane) = if x < metrics.ascii_x() {
        match metrics.hex_hit(x) {
            Some((column, nibble_high)) => (column, nibble_high, CaretPane::Hex),
            // Gutter, the separator spaces between byte pairs, and the gap
            // before the ASCII column are not selectable.
            None => return,
        }
    } else {
        match metrics.ascii_hit(x) {
            Some(column) => (column, true, CaretPane::Ascii),
            None => return,
        }
    };
    let new_caret = (row * BYTES_PER_ROW as u64 + column as u64).min(state.file_len - 1);
    if shift {
        if state.selection_anchor.is_none() {
            state.selection_anchor = Some(state.caret);
        }
    } else {
        state.selection_anchor = None;
    }
    state.caret = new_caret;
    state.nibble_high = nibble_high;
    state.caret_pane = pane;
    let sel = selection_range(&state);
    let status = match sel {
        Some((a, b)) if a != b => format!(
            "Offset 0x{:X} ({}) — selection 0x{:X}..0x{:X} ({} bytes)",
            state.caret,
            state.caret,
            a,
            b,
            b - a + 1
        ),
        _ => format!("Offset 0x{:X} ({})", state.caret, state.caret),
    };
    set_status(&state, &status);
    drop(state);
    widget.grab_focus();
    widget.queue_draw();
    app.refresh_inspector();
}

/// Vertical band of the row whose glyph layout is drawn with its top at
/// `row_top`. The glyphs and the highlight must share one coordinate space:
/// layout origins are top-left, so the band starts at the row top (with a
/// one-pixel inset) instead of one line above it.
fn row_highlight_band(row_top: f32) -> (f32, f32) {
    (row_top + 1.0, ROW_HEIGHT - 2.0)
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
    let range_bg = gtk::gdk::RGBA::new(0.17, 0.43, 0.79, 0.35);
    let search_bg = gtk::gdk::RGBA::new(0.96, 0.72, 0.18, 0.32);
    let mut bytes = [0u8; BYTES_PER_ROW];
    let font = mono_font_description();
    let hex_layout = widget.create_pango_layout(None);
    hex_layout.set_font_description(Some(&font));
    let ascii_layout = widget.create_pango_layout(None);
    ascii_layout.set_font_description(Some(&font));
    let offset_layout = widget.create_pango_layout(None);
    offset_layout.set_font_description(Some(&font));

    let x_hex = LEFT_PAD + GUTTER_WIDTH;
    let metrics = grid_metrics(widget);
    let x_ascii = x_hex + metrics.ascii_x();
    let show_comments = state.plugin_manager.has_enabled_annotation_plugin() || !state.plugin_annotations.is_empty();
    let x_comment = x_ascii + (BYTES_PER_ROW as f32) * metrics.char_width() + ASCII_GAP;
    let header = if show_comments {
        "Offset     00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F     ASCII            Comment"
    } else {
        "Offset     00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F     ASCII"
    };
    offset_layout.set_text(header);
    snapshot.save();
    snapshot.translate(&gtk::graphene::Point::new(LEFT_PAD, TOP_PAD + ROW_HEIGHT));
    snapshot.append_layout(&offset_layout, &muted);
    snapshot.restore();
    let sel = selection_range(&state);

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
        let (band_top, band_height) = row_highlight_band(y);

        // Multi-byte selection highlight (both columns).
        if let Some((a, b)) = sel {
            for col in 0..BYTES_PER_ROW {
                let byte_off = offset + col as u64;
                if byte_off < a || byte_off > b || byte_off >= file_len {
                    continue;
                }
                let hex_rect = gtk::graphene::Rect::new(
                    x_hex + metrics.byte_x(col),
                    band_top,
                    metrics.byte_width(),
                    band_height,
                );
                snapshot.append_color(&range_bg, &hex_rect);
                let ascii_rect = gtk::graphene::Rect::new(
                    x_ascii + col as f32 * metrics.char_width(),
                    band_top,
                    metrics.char_width(),
                    band_height,
                );
                snapshot.append_color(&range_bg, &ascii_rect);
            }
        }

        if let Some(found) = state.highlighter {
            if found / BYTES_PER_ROW as u64 == row {
                let col = (found % BYTES_PER_ROW as u64) as usize;
                let rect = gtk::graphene::Rect::new(
                    x_hex + metrics.byte_x(col),
                    band_top,
                    metrics.byte_width(),
                    band_height,
                );
                snapshot.append_color(&search_bg, &rect);
            }
        }
        let caret_row = state.caret / BYTES_PER_ROW as u64;
        let caret_col = (state.caret % BYTES_PER_ROW as u64) as usize;
        if caret_row == row {
            match state.caret_pane {
                CaretPane::Hex => {
                    let nibble_x = if state.nibble_high { 0.0 } else { metrics.char_width() };
                    let rect = gtk::graphene::Rect::new(
                        x_hex + metrics.byte_x(caret_col) + nibble_x,
                        band_top,
                        metrics.char_width(),
                        band_height,
                    );
                    snapshot.append_color(&selected_bg, &rect);
                }
                CaretPane::Ascii => {
                    let rect = gtk::graphene::Rect::new(
                        x_ascii + caret_col as f32 * metrics.char_width(),
                        band_top,
                        metrics.char_width(),
                        band_height,
                    );
                    snapshot.append_color(&selected_bg, &rect);
                }
            }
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

        if show_comments {
            let mut entries: Vec<(usize, String)> = Vec::new();
            for col in 0..BYTES_PER_ROW {
                let byte_off = offset + col as u64;
                if byte_off >= file_len {
                    break;
                }
                if let Some(comment) = state.plugin_annotations.get(&byte_off) {
                    if !comment.is_empty() {
                        entries.push((col, comment.clone()));
                    }
                }
            }
            if !entries.is_empty() {
                let comment_text = if entries.len() == 1 {
                    entries[0].1.clone()
                } else {
                    entries
                        .iter()
                        .map(|(c, t)| format!("{c:02X}:{t}"))
                        .collect::<Vec<_>>()
                        .join(" | ")
                };
                // Truncate to avoid absurdly wide rendering.
                let max_chars = 80usize;
                let truncated: String = comment_text.chars().take(max_chars).collect();
                let comment_layout = widget.create_pango_layout(None);
                comment_layout.set_font_description(Some(&font));
                if truncated.chars().count() < comment_text.chars().count() {
                    comment_layout.set_text(&format!("{truncated}…"));
                } else {
                    comment_layout.set_text(&truncated);
                }
                let comment_color = gtk::gdk::RGBA::new(0.55, 0.78, 0.55, 1.0);
                snapshot.save();
                snapshot.translate(&gtk::graphene::Point::new(x_comment, y));
                snapshot.append_layout(&comment_layout, &comment_color);
                snapshot.restore();
            }
        }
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
    let shift = mods.contains(gtk::gdk::ModifierType::SHIFT_MASK);

    if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        match key {
            Key::z | Key::Z => {
                drop(state);
                let result = if shift {
                    app.redo(&HexGrid { widget: widget.clone() })
                } else {
                    app.undo(&HexGrid { widget: widget.clone() })
                };
                if let Err(error) = result {
                    let state = app.inner.borrow();
                    set_status(&state, &format!("Undo/redo failed: {error}"));
                }
                app.refresh_inspector();
                return true;
            }
            Key::y | Key::Y => {
                drop(state);
                if let Err(error) = app.redo(&HexGrid { widget: widget.clone() }) {
                    let state = app.inner.borrow();
                    set_status(&state, &format!("Redo failed: {error}"));
                }
                app.refresh_inspector();
                return true;
            }
            Key::c | Key::C => {
                drop(state);
                match app.copy_selection_to_clipboard(widget) {
                    Ok(n) => {
                        let st = app.inner.borrow();
                        set_status(&st, &format!("Copied {n} byte(s) as hex"));
                    }
                    Err(err) => {
                        let st = app.inner.borrow();
                        set_status(&st, &format!("Copy failed: {err}"));
                    }
                }
                return true;
            }
            Key::v | Key::V => {
                // Paste is async in GTK4; read clipboard text then overwrite.
                drop(state);
                let app_for_paste = app.clone();
                let grid = HexGrid { widget: widget.clone() };
                let clipboard = widget.clipboard();
                clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
                    match result {
                        Ok(Some(text)) => {
                            if let Err(err) = app_for_paste.paste_hex_overwrite(text.as_str(), &grid) {
                                let st = app_for_paste.inner.borrow();
                                set_status(&st, &format!("Paste failed: {err}"));
                            }
                        }
                        Ok(None) => {
                            let st = app_for_paste.inner.borrow();
                            set_status(&st, "Clipboard is empty");
                        }
                        Err(err) => {
                            let st = app_for_paste.inner.borrow();
                            set_status(&st, &format!("Paste failed: {err}"));
                        }
                    }
                });
                return true;
            }
            Key::a | Key::A => {
                // Select all.
                state.selection_anchor = Some(0);
                state.caret = file_len - 1;
                let (a, b) = (0u64, file_len - 1);
                set_status(&state, &format!("Selected 0x{a:X}..0x{b:X} ({} bytes)", b - a + 1));
                drop(state);
                widget.queue_draw();
                app.refresh_inspector();
                return true;
            }
            Key::b | Key::B => {
                drop(state);
                app.toggle_bookmark();
                return true;
            }
            _ => {}
        }
    }

    // Bookmark / search-result navigation shortcuts (grid-focused).
    if !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        match key {
            Key::F2 => {
                drop(state);
                let dir = if shift {
                    SearchDirection::Backward
                } else {
                    SearchDirection::Forward
                };
                app.goto_bookmark(dir, &HexGrid { widget: widget.clone() });
                return true;
            }
            Key::F3 => {
                drop(state);
                let query = app
                    .inner
                    .borrow()
                    .search_entry
                    .as_ref()
                    .map(|e| e.text().to_string())
                    .unwrap_or_default();
                let grid = HexGrid { widget: widget.clone() };
                if app.has_search_results_for(&query) {
                    let dir = if shift {
                        SearchDirection::Backward
                    } else {
                        SearchDirection::Forward
                    };
                    app.goto_search_result(dir, &grid);
                } else {
                    let mode = search_mode_from_combo(&app.inner.borrow().search_mode_combo);
                    let wrap = app
                        .inner
                        .borrow()
                        .wrap_check
                        .as_ref()
                        .is_some_and(|c| c.is_active());
                    if let Ok(pattern) = parse_search_pattern_for_mode(&query, mode) {
                        if !pattern.is_empty() {
                            let dir = if shift {
                                SearchDirection::Backward
                            } else {
                                SearchDirection::Forward
                            };
                            app.search(pattern, &grid, dir, wrap, false);
                            app.remember_search(&query);
                        }
                    }
                }
                return true;
            }
            _ => {}
        }
    }

    // ASCII pane: printable characters overwrite the whole byte (feature 2).
    if state.caret_pane == CaretPane::Ascii && !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) && !mods.contains(gtk::gdk::ModifierType::ALT_MASK) {
        if let Some(ch) = key.to_unicode() {
            if (' '..='~').contains(&ch) {
                if !state.edit_mode {
                    set_status(&state, "View mode: enable Edit Mode to edit bytes");
                    return true;
                }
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
                let after = ch as u8;
                let offset = state.caret;
                if let Err(error) = document.apply_edit(offset, before, after) {
                    set_status(&state, &format!("Edit failed: {error}"));
                    return true;
                }
                drop(document);
                state.selection_anchor = None;
                state.caret = state.caret.saturating_add(1).min(file_len - 1);
                state.nibble_high = true;
                AppState::update_edit_actions(&state);
                set_status(&state, &format!("Edited 0x{offset:X} = '{ch}'"));
                let row = state.caret / BYTES_PER_ROW as u64;
                if row < state.top_row {
                    state.top_row = row;
                } else if row >= state.top_row.saturating_add(page_size) {
                    state.top_row = row.saturating_sub(page_size.saturating_sub(1));
                }
                if let Some(adj) = &state.adjustment { adj.set_value(state.top_row as f64); }
                drop(state);
                widget.queue_draw();
                app.refresh_inspector();
                return true;
            }
        }
    }

    // Hex pane: hex digit edits a nibble.
    if state.caret_pane == CaretPane::Hex {
        if let Some(value) = key.to_unicode().and_then(|c| c.to_digit(16)) {
            if !mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) && !mods.contains(gtk::gdk::ModifierType::ALT_MASK) {
                if !state.edit_mode {
                    set_status(&state, "View mode: enable Edit Mode to edit bytes");
                    return true;
                }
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
                // Release the document lock before touching helpers that lock it again.
                // `std::sync::Mutex` is not re-entrant, so keeping this guard alive across
                // `update_edit_actions` deadlocks the GTK main thread on the next keystroke.
                drop(document);
                state.selection_anchor = None;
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
                let row = state.caret / BYTES_PER_ROW as u64;
                if row < state.top_row { state.top_row = row; }
                else if row >= state.top_row.saturating_add(page_size) {
                    state.top_row = row.saturating_sub(page_size.saturating_sub(1));
                }
                if let Some(adj) = &state.adjustment { adj.set_value(state.top_row as f64); }
                drop(state);
                widget.queue_draw();
                app.refresh_inspector();
                return true;
            }
        }
    }

    // Navigation (supports Shift to extend selection).
    let nav = matches!(
        key,
        Key::Up
            | Key::Down
            | Key::Left
            | Key::Right
            | Key::Page_Up
            | Key::Page_Down
            | Key::Home
            | Key::End
    );
    if nav {
        if shift {
            if state.selection_anchor.is_none() {
                state.selection_anchor = Some(state.caret);
            }
        } else {
            state.selection_anchor = None;
        }
    }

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
            if state.caret_pane == CaretPane::Ascii {
                state.caret = state.caret.saturating_sub(1);
            } else if !state.nibble_high {
                state.nibble_high = true;
            } else if state.caret > 0 {
                state.caret -= 1;
                state.nibble_high = false;
            }
        }
        Key::Right => {
            if state.caret_pane == CaretPane::Ascii {
                state.caret = state.caret.saturating_add(1).min(file_len - 1);
            } else if state.nibble_high {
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
            if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                state.caret = 0;
            } else {
                let row = state.caret / BYTES_PER_ROW as u64;
                state.caret = row * BYTES_PER_ROW as u64;
            }
            state.nibble_high = true;
        }
        Key::End => {
            if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                state.caret = file_len - 1;
            } else {
                let row = state.caret / BYTES_PER_ROW as u64;
                state.caret = ((row + 1) * BYTES_PER_ROW as u64 - 1).min(file_len - 1);
            }
            state.nibble_high = false;
        }
        Key::Escape => {
            state.highlighter = None;
            state.selection_anchor = None;
        }
        _ => return false,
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
    let sel = selection_range(&state);
    let status = match sel {
        Some((a, b)) if a != b => format!(
            "Offset 0x{:X} ({}) — selection 0x{:X}..0x{:X} ({} bytes)",
            state.caret, state.caret, a, b, b - a + 1
        ),
        _ => format!("Offset 0x{:X} / {}", state.caret, state.caret),
    };
    set_status(&state, &status);
    drop(state);
    widget.queue_draw();
    app.refresh_inspector();
    true
}

#[cfg(test)]
mod m4_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn inspector_text_shows_values() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("hexforge-inspector-{nanos}.bin"));
        std::fs::write(&path, [0x41u8, 0x42, 0x43, 0x44, 0x00, 0xFF, 0x7F, 0x80]).unwrap();
        let doc = EditableDocument::open(&path).unwrap();
        let doc = Arc::new(Mutex::new(doc));
        let text = inspector_text(Some(&doc), 0, 8);
        assert!(text.contains("Offset:  0x0 (0)"));
        assert!(text.contains("Byte:    0x41   65  01000001"));
        assert!(text.contains("ASCII:   'A'"));
        assert!(text.contains("u16 LE:  16961 (0x4241)"));
        assert!(text.contains("u16 BE:  16706 (0x4142)"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn bookmarks_text_marks_current_and_empty() {
        let empty = bookmarks_text(&[], 0);
        assert!(empty.contains("No bookmarks"));
        let text = bookmarks_text(&[0x10, 0x20, 0x30], 0x20);
        assert!(text.contains(">  2. 0x20 (32)"));
        assert!(text.contains("   1. 0x10 (16)"));
        assert!(text.contains("Ctrl+B toggle"));
    }

    #[test]
    fn search_result_navigation_state() {
        let state = AppState::new();
        {
            let mut st = state.inner.borrow_mut();
            st.search_results = vec![0x10, 0x20, 0x30];
            st.search_results_query = Some("aa bb".to_string());
            st.search_result_index = 0;
        }
        assert!(state.has_search_results_for("aa bb"));
        assert!(state.has_search_results_for("  aa bb  "));
        assert!(!state.has_search_results_for("aa bc"));
        assert!(!AppState::new().has_search_results_for("aa bb"));
    }
}

#[cfg(test)]
mod ui_regressions {
    use super::*;

    // Regression coverage for the two GTK re-entrancy crashes on the key path and
    // for the selection highlight's vertical position.
    // Kept as a single test because GTK can only be initialized once per process
    // and libtest gives every test its own thread. Needs a display (run under
    // Xvfb in CI); skips cleanly when none is available.
    #[test]
    fn keys_and_selection_band() {
        if gtk::init().is_err() {
            eprintln!("skipping: GTK display unavailable");
            return;
        }
        let path = std::env::temp_dir().join(format!(
            "hexforge-key-{}.bin",
            std::process::id()
        ));
        let mut data = vec![0u8; 64];
        data[0] = 0x61;
        std::fs::write(&path, data).unwrap();
        let state = AppState::new();
        let grid = HexGrid::new(state.clone());
        let adjustment = gtk::Adjustment::new(0.0, 0.0, 1.0, 1.0, 16.0, 1.0);
        connect_scroll_adjustment(&state, &adjustment, &grid);
        {
            let mut st = state.inner.borrow_mut();
            st.adjustment = Some(adjustment.clone());
            st.visible_rows = 1; // simulate a 1-row viewport so goto must scroll
        }
        state.open_path(path.clone(), &grid).unwrap();
        state.inner.borrow_mut().visible_rows = 1; // open_path keeps visible_rows; be explicit

        // 0. View mode blocks edits (feature: edit/view mode lock).
        state.inner.borrow_mut().edit_mode = false;
        let handled_locked = handle_key(&state, &grid.widget, gdk::Key::b, gdk::ModifierType::empty());
        assert!(handled_locked, "locked key should be consumed with status");
        let byte_locked = state
            .inner
            .borrow()
            .document
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .read_byte(0)
            .unwrap();
        assert_eq!(byte_locked, 0x61, "view mode must not modify bytes");

        // 1. Pressing a hex digit must not deadlock on the document mutex.
        state.inner.borrow_mut().edit_mode = true;
        let handled = handle_key(&state, &grid.widget, gdk::Key::a, gdk::ModifierType::empty());
        assert!(handled, "hex digit key should be handled");
        let byte = state
            .inner
            .borrow()
            .document
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .read_byte(0)
            .unwrap();
        assert_eq!(byte, 0xA1, "high nibble of 0x61 becomes 0xA1");

        // 2. Revealing a lower row calls `set_value` while `inner` is borrowed;
        //    the handler must not re-borrow (that panicked and aborted the app).
        state.goto(20, &grid);
        assert_eq!(state.inner.borrow().caret, 20);
        assert_eq!(state.inner.borrow().top_row, 1);

        // 3. A real scrollbar drag (no borrow held) must still update `top_row`.
        adjustment.set_value(3.0);
        assert_eq!(state.inner.borrow().top_row, 3);

        // 3b. Mouse/page scroll moves by a viewport page, not by a single row.
        {
            let mut st = state.inner.borrow_mut();
            st.visible_rows = 2;
            st.top_row = 0;
        }
        state.scroll_pages(1.0, &grid); // down
        assert_eq!(
            state.inner.borrow().top_row,
            2,
            "wheel down should move one page (2 rows)"
        );
        state.scroll_pages(1.0, &grid); // down again, clamped
        assert_eq!(
            state.inner.borrow().top_row,
            2,
            "wheel down should clamp at end"
        );
        state.scroll_pages(-1.0, &grid); // up
        assert_eq!(
            state.inner.borrow().top_row,
            0,
            "wheel up should move one page back"
        );

        // 4. The blue selection band must land on the row that holds the glyphs,
        //    not one row above it. Render the widget offscreen and look for the
        //    selection colour in the first hex column.
        {
            let mut state = state.inner.borrow_mut();
            state.top_row = 0;
            state.caret = 0;
            state.nibble_high = true;
        }
        grid.queue_draw();
        let window = gtk::Window::new();
        window.set_default_size(1000, 480);
        window.set_child(Some(&grid.widget));
        window.present();
        for _ in 0..20 {
            while glib::MainContext::default().iteration(false) {}
        }
        let (w, h) = (grid.widget.width(), grid.widget.height());
        assert!(w > 0 && h > 0, "grid must be allocated before snapshotting");
        let snapshot = gtk::Snapshot::new();
        window.snapshot_child(&grid.widget, &snapshot);
        let node = snapshot.to_node().expect("render node");
        let mut surface =
            gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, w, h).unwrap();
        node.draw(&gtk::cairo::Context::new(&surface).unwrap());
        surface.flush();
        let (stride, width, height) = (
            surface.stride() as usize,
            surface.width() as usize,
            surface.height() as usize,
        );
        let data = surface.data().unwrap();
        let metrics = grid_metrics(&grid.widget);
        let x0 = (LEFT_PAD + GUTTER_WIDTH) as usize;
        let x1 = (x0 + metrics.char_width().floor() as usize).max(x0 + 1).min(width);
        let blue_rows: Vec<usize> = (0..height)
            .filter(|&y| {
                (x0..x1).any(|x| {
                    let i = y * stride + x * 4;
                    let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
                    b - r > 40 && b - g > 20
                })
            })
            .collect();
        let row_top = TOP_PAD + ROW_HEIGHT * 2.0;
        assert!(
            blue_rows.len() >= 10,
            "selection band not rendered: {blue_rows:?}"
        );
        assert!(
            blue_rows
                .iter()
                .all(|&y| y as f32 >= row_top && (y as f32) < row_top + ROW_HEIGHT),
            "selection band must stay on the selected row: {blue_rows:?}"
        );

        std::fs::remove_file(&path).ok();
    }
}
