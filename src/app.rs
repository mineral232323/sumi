use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::f64::consts::{PI, TAU};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::gdk;
use gtk::glib;
use gtk::glib::translate::IntoGlib;
use gtk::prelude::*;
use gtk::{pango, Orientation};
use libadwaita as adw;
use libadwaita::prelude::*;

use crate::canvas::{Canvas, Tool, ViewInfo};
use crate::model::{
    is_hex_color, now_secs, Note, NoteKind, NoteMeta, PaperPattern, PaperSize, PenPreset,
    SavedView, ShapeKind, ToolSettings, ERASER_SIZE_RANGE, HIGHLIGHTER_SIZE_RANGE, PEN_SIZE_RANGE,
};
use crate::pdf::{self, PdfDoc};
use crate::store::{SaveWorker, Store};

/// Writing stops for this long and the note is saved, so a burst of strokes
/// costs one save instead of one write per stroke.
const AUTOSAVE_DEBOUNCE_SECONDS: u32 = 4;

/// Backstop for anything the debounce missed, such as a change that never
/// reaches `mark_dirty`.
const AUTOSAVE_SECONDS: u32 = 60;

const PEN_COLORS: [(&str, &str); 6] = [
    ("ink", "#23262b"),
    ("blue", "#2f6fed"),
    ("red", "#e5484d"),
    ("green", "#2e9e6b"),
    ("amber", "#f59e0b"),
    ("violet", "#8b5cf6"),
];

const HIGHLIGHT_COLORS: [(&str, &str); 5] = [
    ("yellow", "#ffe066"),
    ("green", "#a7f3b5"),
    ("blue", "#9bd7ff"),
    ("pink", "#ffc2e2"),
    ("orange", "#ffd3a5"),
];

/// One quick pen preset: a swatch that applies a colour and width, or stores
/// the current ones when right-clicked.
struct PresetButton {
    button: gtk::Button,
    provider: gtk::CssProvider,
    class: String,
}

struct Toolbar {
    root: gtk::Box,
    pen: gtk::ToggleButton,
    highlighter: gtk::ToggleButton,
    eraser: gtk::ToggleButton,
    shape: gtk::ToggleButton,
    select: gtk::ToggleButton,
    hand: gtk::ToggleButton,
    shape_picker: gtk::Box,
    shape_buttons: Vec<(gtk::ToggleButton, ShapeKind)>,
    shape_fill: gtk::ToggleButton,
    palette: gtk::Box,
    pen_palette: gtk::Box,
    highlight_palette: gtk::Box,
    size: gtk::Scale,
    size_value: gtk::Label,
    swatches: Vec<(gtk::Button, String, bool)>,
    presets: Vec<PresetButton>,
    custom_color: gtk::Button,
    custom_provider: gtk::CssProvider,
}

impl Toolbar {
    fn button(&self, tool: Tool) -> &gtk::ToggleButton {
        match tool {
            Tool::Pen => &self.pen,
            Tool::Highlighter => &self.highlighter,
            Tool::Eraser => &self.eraser,
            Tool::Shape => &self.shape,
            Tool::Select => &self.select,
            Tool::Hand => &self.hand,
        }
    }
}

#[derive(Clone, Copy)]
enum WheelAction {
    Tool(Tool),
    Undo,
    Redo,
}

struct WheelButton {
    button: gtk::Button,
    action: WheelAction,
}

const WHEEL_SIZE: i32 = 268;
const WHEEL_RADIUS: f64 = 92.0;
const WHEEL_BUTTON: i32 = 50;
const WHEEL_CENTER: i32 = 42;

struct ToolWheel {
    root: gtk::Fixed,
    circle: gtk::Overlay,
    buttons: Vec<WheelButton>,
    center: gtk::Button,
    position: Rc<Cell<(f64, f64)>>,
}

impl ToolWheel {
    fn new() -> Self {
        let root = gtk::Fixed::new();
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.set_halign(gtk::Align::Fill);
        root.set_valign(gtk::Align::Fill);
        root.set_can_target(true);
        root.set_visible(false);

        let circle = gtk::Overlay::new();
        circle.add_css_class("sumi-wheel");
        circle.set_size_request(WHEEL_SIZE, WHEEL_SIZE);
        circle.set_can_target(true);

        let layout = gtk::Fixed::new();
        circle.set_child(Some(&layout));

        // Add new wheel entries here. The layout distributes them evenly.
        let entries = [
            ("sumi-pen-symbolic", "ペン", WheelAction::Tool(Tool::Pen)),
            (
                "sumi-highlighter-symbolic",
                "マーカー",
                WheelAction::Tool(Tool::Highlighter),
            ),
            (
                "sumi-eraser-symbolic",
                "消しゴム",
                WheelAction::Tool(Tool::Eraser),
            ),
            (
                "sumi-hand-symbolic",
                "手のひら",
                WheelAction::Tool(Tool::Hand),
            ),
            (
                "sumi-select-symbolic",
                "選択",
                WheelAction::Tool(Tool::Select),
            ),
            (
                "sumi-shape-symbolic",
                "図形",
                WheelAction::Tool(Tool::Shape),
            ),
            ("edit-undo-symbolic", "元に戻す", WheelAction::Undo),
            ("edit-redo-symbolic", "やり直す", WheelAction::Redo),
        ];

        let count = entries.len() as f64;
        let center = WHEEL_SIZE as f64 / 2.0;
        let mut buttons = Vec::new();
        for (index, (icon, label, action)) in entries.into_iter().enumerate() {
            let angle = -PI / 2.0 + TAU * index as f64 / count;
            let button = gtk::Button::from_icon_name(icon);
            button.add_css_class("wheel-item");
            button.set_size_request(WHEEL_BUTTON, WHEEL_BUTTON);
            button.set_tooltip_text(Some(label));
            button.set_focus_on_click(false);
            layout.put(
                &button,
                center + WHEEL_RADIUS * angle.cos() - WHEEL_BUTTON as f64 / 2.0,
                center + WHEEL_RADIUS * angle.sin() - WHEEL_BUTTON as f64 / 2.0,
            );
            buttons.push(WheelButton { button, action });
        }

        let center_button = gtk::Button::from_icon_name("window-close-symbolic");
        center_button.add_css_class("wheel-center");
        center_button.set_size_request(WHEEL_CENTER, WHEEL_CENTER);
        center_button.set_tooltip_text(Some("閉じる"));
        center_button.set_focus_on_click(false);
        layout.put(
            &center_button,
            center - WHEEL_CENTER as f64 / 2.0,
            center - WHEEL_CENTER as f64 / 2.0,
        );

        root.put(&circle, 0.0, 0.0);

        Self {
            root,
            circle,
            buttons,
            center: center_button,
            position: Rc::new(Cell::new((0.0, 0.0))),
        }
    }

    /// Ring the entry of the tool that is already active, so the wheel shows
    /// the current state when it opens.
    fn set_active_tool(&self, active: Tool) {
        for item in &self.buttons {
            let matches = matches!(item.action, WheelAction::Tool(tool) if tool == active);
            if matches {
                item.button.add_css_class("wheel-item-active");
            } else {
                item.button.remove_css_class("wheel-item-active");
            }
        }
    }

    fn open(&self, x: f64, y: f64, width: f64, height: f64) {
        let size = WHEEL_SIZE as f64;
        let max_x = (width - size).max(0.0);
        let max_y = (height - size).max(0.0);
        let px = (x - size / 2.0).clamp(0.0, max_x);
        let py = (y - size / 2.0).clamp(0.0, max_y);
        self.position.set((px, py));
        self.root.move_(&self.circle, px, py);
        self.root.set_visible(true);
    }

    fn close(&self) {
        self.root.set_visible(false);
    }

    fn is_open(&self) -> bool {
        self.root.is_visible()
    }
}

struct RowWidgets {
    title: gtk::Label,
    subtitle: gtk::Label,
}

/// Everything `update_view` derives from `ViewInfo`, kept so a repeated update
/// only touches the widgets whose value actually changed.
#[derive(Clone, PartialEq)]
struct LastView {
    zoom_label: String,
    has_note: bool,
    can_undo: bool,
    can_redo: bool,
    save_sensitive: bool,
    show_pages: bool,
    page_label: String,
    add_page_visible: bool,
}

/// Carries a downgraded `Rc<App>` to the save worker, which only hands it back
/// to `MainContext::invoke`.
struct SendWeak<T>(Weak<T>);

// SAFETY: the `Rc` is cloned and dropped by the closure that `invoke` runs on
// the main thread. The worker thread only moves this pointer around.
unsafe impl<T> Send for SendWeak<T> {}

impl<T> Clone for SendWeak<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> SendWeak<T> {
    fn upgrade(&self) -> Option<Rc<T>> {
        self.0.upgrade()
    }
}

struct AppState {
    metas: Vec<NoteMeta>,
    displayed: Vec<String>,
    rows: HashMap<String, RowWidgets>,
    active_id: Option<String>,
    active_kind: Option<NoteKind>,
    active_tool: Tool,
    last_non_eraser: Tool,
    pen_color: String,
    highlight_color: String,
    pen_size: f64,
    highlighter_size: f64,
    eraser_size: f64,
    shape_kind: ShapeKind,
    shape_filled: bool,
    eraser_marker_only: bool,
    presets: Vec<PenPreset>,
    /// One-finger touch pans instead of drawing.
    touch_pan: bool,
    /// Ids of notes with unsaved changes.
    pending: HashSet<String>,
    /// Notes whose background write failed, so the next flush rewrites every
    /// page: the canvas has already forgotten which ones had changed.
    needs_full_save: HashSet<String>,
    /// The values last pushed into the header and pills.
    last_view: Option<LastView>,
    rebuilding: bool,
    adjusting: bool,
    syncing_toggle: bool,
}

impl AppState {
    fn new(settings: ToolSettings) -> Self {
        Self {
            metas: Vec::new(),
            displayed: Vec::new(),
            rows: HashMap::new(),
            active_id: None,
            active_kind: None,
            active_tool: settings.tool,
            last_non_eraser: if settings.tool == Tool::Eraser {
                Tool::Pen
            } else {
                settings.tool
            },
            pen_color: settings.pen_color.clone(),
            highlight_color: settings.highlight_color.clone(),
            pen_size: settings.pen_size,
            highlighter_size: settings.highlighter_size,
            eraser_size: settings.eraser_size,
            shape_kind: settings.shape_kind,
            shape_filled: settings.shape_filled,
            eraser_marker_only: settings.eraser_marker_only,
            presets: settings.presets.clone(),
            touch_pan: settings.touch_pan,
            pending: HashSet::new(),
            needs_full_save: HashSet::new(),
            last_view: None,
            rebuilding: false,
            adjusting: false,
            syncing_toggle: false,
        }
    }

    fn tool_settings(&self) -> ToolSettings {
        ToolSettings {
            pen_size: self.pen_size,
            highlighter_size: self.highlighter_size,
            eraser_size: self.eraser_size,
            tool: self.active_tool,
            pen_color: self.pen_color.clone(),
            highlight_color: self.highlight_color.clone(),
            shape_kind: self.shape_kind,
            shape_filled: self.shape_filled,
            eraser_marker_only: self.eraser_marker_only,
            presets: self.presets.clone(),
            touch_pan: self.touch_pan,
        }
    }
}

thread_local! {
    /// Keeps the Rc-based application state alive for the whole GTK main loop.
    static APP_HOLDER: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

struct App {
    window: adw::ApplicationWindow,
    toast: adw::ToastOverlay,
    split: adw::OverlaySplitView,
    stack: gtk::Stack,
    canvas: Canvas,
    note_list: gtk::ListBox,
    search: gtk::SearchEntry,
    window_title: adw::WindowTitle,
    sidebar_toggle: gtk::ToggleButton,
    undo_btn: gtk::Button,
    redo_btn: gtk::Button,
    save_btn: gtk::Button,
    wheel: ToolWheel,
    content_menu: gtk::MenuButton,
    add_menu: gtk::MenuButton,
    toolbar: Toolbar,
    page_pill: gtk::Box,
    zoom_pill: gtk::Box,
    page_label: gtk::Button,
    zoom_label: gtk::Button,
    prev_btn: gtk::Button,
    next_btn: gtk::Button,
    add_page_btn: gtk::Button,
    store: RefCell<Store>,
    /// Writes notes off the UI thread, so a large page never stalls a frame.
    save_worker: SaveWorker,
    state: RefCell<AppState>,
    /// Pending autosave, cancelled and restarted on every change.
    autosave: Cell<Option<glib::SourceId>>,
    /// Notes dropped from the sidebar whose files are still on disk, so the
    /// toast can put them back.
    trash: RefCell<Vec<String>>,
}

pub fn build(application: &adw::Application) {
    let store = match Store::open() {
        Ok(store) => store,
        Err(error) => {
            show_error(application, &error);
            return;
        }
    };
    let stored_settings = store.load_tool_settings();
    let save_worker = match store.spawn_save_worker() {
        Ok(worker) => worker,
        Err(error) => {
            show_error(application, &error);
            return;
        }
    };

    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("Sumi")
        .default_width(1260)
        .default_height(860)
        .width_request(640)
        .height_request(460)
        .build();
    window.set_icon_name(Some(crate::APP_ID));

    let canvas = Canvas::new();
    canvas.area.set_hexpand(true);
    canvas.area.set_vexpand(true);

    let toolbar = build_toolbar();

    let (page_pill, page_label, prev_btn, next_btn, add_page_btn) = build_page_pill();
    page_pill.set_halign(gtk::Align::Start);
    page_pill.set_valign(gtk::Align::Start);
    page_pill.set_margin_start(18);
    page_pill.set_margin_top(18);

    let (zoom_pill, zoom_label) = build_zoom_pill();

    // The toolbar and the zoom pill are both anchored to the bottom edge. A wide
    // window keeps them on one row; below NARROW_WIDTH they are stacked, because
    // a toolbar that grows (shape picker, palettes) would otherwise run into the
    // pill. The pill is 18 px from the bottom and about 46 px tall, so the
    // stacked toolbar sits above it.
    const ZOOM_PILL_ROW: i32 = 18 + 46;
    const NARROW_WIDTH: f64 = 1400.0;
    zoom_pill.set_halign(gtk::Align::End);
    zoom_pill.set_valign(gtk::Align::End);
    zoom_pill.set_margin_end(18);
    zoom_pill.set_margin_bottom(18);
    toolbar.root.set_halign(gtk::Align::Center);
    toolbar.root.set_valign(gtk::Align::End);
    toolbar.root.set_margin_bottom(22);

    let wheel = ToolWheel::new();

    let canvas_overlay = gtk::Overlay::new();
    canvas_overlay.set_child(Some(&canvas.area));
    canvas_overlay.add_overlay(&toolbar.root);
    canvas_overlay.add_overlay(&page_pill);
    canvas_overlay.add_overlay(&zoom_pill);
    canvas_overlay.add_overlay(&wheel.root);
    canvas_overlay.set_hexpand(true);
    canvas_overlay.set_vexpand(true);

    toolbar.root.set_visible(false);
    page_pill.set_visible(false);
    zoom_pill.set_visible(false);

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(160);
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    stack.add_named(&canvas_overlay, Some("canvas"));

    let window_title = adw::WindowTitle::new("Sumi", "ノートを選択してください");

    let content_toolbar = adw::ToolbarView::new();
    let content_header = adw::HeaderBar::new();
    content_header.set_show_start_title_buttons(false);

    let sidebar_toggle = gtk::ToggleButton::new();
    sidebar_toggle.set_icon_name("sidebar-show-symbolic");
    sidebar_toggle.set_tooltip_text(Some("サイドバー"));
    sidebar_toggle.add_css_class("flat");
    sidebar_toggle.set_active(true);
    content_header.pack_start(&sidebar_toggle);

    let undo_btn = gtk::Button::from_icon_name("edit-undo-symbolic");
    undo_btn.set_tooltip_text(Some("元に戻す (Ctrl+Z)"));
    undo_btn.add_css_class("flat");
    undo_btn.set_sensitive(false);
    content_header.pack_start(&undo_btn);

    let redo_btn = gtk::Button::from_icon_name("edit-redo-symbolic");
    redo_btn.set_tooltip_text(Some("やり直す (Ctrl+Shift+Z)"));
    redo_btn.add_css_class("flat");
    redo_btn.set_sensitive(false);
    content_header.pack_start(&redo_btn);

    let save_btn = gtk::Button::from_icon_name("document-save-symbolic");
    save_btn.set_tooltip_text(Some("保存 (Ctrl+S) · 60秒ごとに自動保存"));
    save_btn.add_css_class("flat");
    save_btn.set_sensitive(false);
    content_header.pack_start(&save_btn);

    content_header.set_title_widget(Some(&window_title));

    let content_menu = gtk::MenuButton::new();
    content_menu.set_icon_name("open-menu-symbolic");
    content_menu.set_tooltip_text(Some("ノートメニュー"));
    content_menu.add_css_class("flat");
    content_menu.set_sensitive(false);
    content_header.pack_end(&content_menu);

    content_toolbar.add_top_bar(&content_header);
    content_toolbar.set_content(Some(&stack));
    content_toolbar.set_vexpand(true);

    let note_list = gtk::ListBox::new();
    note_list.set_selection_mode(gtk::SelectionMode::Single);
    note_list.add_css_class("navigation-sidebar");
    note_list.set_activate_on_single_click(true);

    let sidebar_toolbar = adw::ToolbarView::new();
    sidebar_toolbar.add_css_class("sumi-sidebar");
    let sidebar_header = adw::HeaderBar::new();
    sidebar_header.set_show_start_title_buttons(false);
    sidebar_header.set_show_end_title_buttons(false);
    sidebar_header.set_title_widget(Some(&adw::WindowTitle::new("Sumi", "手書きノート")));

    let add_menu = gtk::MenuButton::new();
    add_menu.set_icon_name("list-add-symbolic");
    add_menu.set_tooltip_text(Some("新規ノート"));
    add_menu.add_css_class("flat");
    sidebar_header.pack_end(&add_menu);
    sidebar_toolbar.add_top_bar(&sidebar_header);

    let sidebar_body = gtk::Box::new(Orientation::Vertical, 0);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("ノートを検索"));
    search.set_margin_top(2);
    search.set_margin_bottom(8);
    search.set_margin_start(12);
    search.set_margin_end(12);
    search.add_css_class("sumi-search");

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_vexpand(true);
    scroller.set_child(Some(&note_list));

    let placeholder = gtk::Label::new(Some("ノートがありません"));
    placeholder.add_css_class("dim-label");
    placeholder.set_margin_top(28);
    note_list.set_placeholder(Some(&placeholder));

    sidebar_body.append(&search);
    sidebar_body.append(&scroller);
    sidebar_toolbar.set_content(Some(&sidebar_body));

    let split = adw::OverlaySplitView::new();
    split.set_sidebar(Some(&sidebar_toolbar));
    split.set_content(Some(&content_toolbar));
    split.set_show_sidebar(true);
    split.set_sidebar_width_unit(adw::LengthUnit::Px);
    split.set_sidebar_width_fraction(312.0);
    split.set_min_sidebar_width(250.0);
    split.set_max_sidebar_width(360.0);
    split.set_enable_show_gesture(true);
    split.set_enable_hide_gesture(true);

    let toast = adw::ToastOverlay::new();
    toast.set_child(Some(&split));
    window.set_content(Some(&toast));

    let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        820.0,
        adw::LengthUnit::Px,
    ));
    breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
    breakpoint.add_setter(&split, "show-sidebar", Some(&false.to_value()));
    window.add_breakpoint(breakpoint);

    // Narrow windows stack the zoom pill under the toolbar so the two cannot
    // overlap; wide ones keep the toolbar on the bottom edge.
    let stacked = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        NARROW_WIDTH,
        adw::LengthUnit::Px,
    ));
    stacked.add_setter(
        &toolbar.root,
        "margin-bottom",
        Some(&(ZOOM_PILL_ROW + 8).to_value()),
    );
    window.add_breakpoint(stacked);

    let app = Rc::new(App {
        window,
        toast,
        split,
        stack,
        canvas,
        note_list,
        search,
        window_title,
        sidebar_toggle,
        undo_btn,
        redo_btn,
        save_btn,
        wheel,
        content_menu,
        add_menu,
        toolbar,
        page_pill,
        zoom_pill,
        page_label,
        zoom_label,
        prev_btn,
        next_btn,
        add_page_btn,
        store: RefCell::new(store),
        save_worker,
        state: RefCell::new(AppState::new(stored_settings)),
        autosave: Cell::new(None),
        trash: RefCell::new(Vec::new()),
    });

    // A failed background write has to surface on the main loop, where the
    // note can go back into the pending set and the toast can be shown.
    {
        let weak = SendWeak(Rc::downgrade(&app));
        app.save_worker.set_error_handler(Box::new(move |note_id, error| {
            let weak = weak.clone();
            let note_id = note_id.to_string();
            let error = error.to_string();
            glib::MainContext::default().invoke(move || {
                if let Some(app) = weak.upgrade() {
                    app.on_save_error(&note_id, &error);
                }
            });
        }));
    }

    app.wire();
    app.restore_tool_settings();
    app.refresh_presets();
    app.window.present();
    APP_HOLDER.with(|slot| {
        *slot.borrow_mut() = Some(app);
    });
}

fn show_error(application: &adw::Application, message: &str) {
    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("Sumi")
        .default_width(560)
        .default_height(360)
        .build();
    let page = adw::StatusPage::new();
    page.set_icon_name(Some("dialog-error-symbolic"));
    page.set_title("Sumiを起動できません");
    page.set_description(Some(message));
    window.set_content(Some(&page));
    window.present();
}

fn build_toolbar() -> Toolbar {
    let root = gtk::Box::new(Orientation::Horizontal, 7);
    root.add_css_class("sumi-toolbar");

    // The order matches the 1-6 shortcuts: pen, marker, eraser, hand, select,
    // shape.
    let pen = tool_button("sumi-pen-symbolic", "ペン (1)");
    let highlighter = tool_button("sumi-highlighter-symbolic", "マーカー (2)");
    let eraser = tool_button("sumi-eraser-symbolic", "消しゴム (3)");
    let hand = tool_button("sumi-hand-symbolic", "移動 (4)");
    let select = tool_button("sumi-select-symbolic", "選択 (5)");
    let shape = tool_button("sumi-shape-symbolic", "図形 (6)");
    highlighter.set_group(Some(&pen));
    eraser.set_group(Some(&pen));
    select.set_group(Some(&pen));
    hand.set_group(Some(&pen));
    shape.set_group(Some(&pen));
    pen.set_active(true);

    root.append(&pen);
    root.append(&highlighter);
    root.append(&eraser);
    root.append(&hand);
    root.append(&select);
    root.append(&shape);
    root.append(&separator());

    // Shape picker, only visible while the shape tool is active.
    let shape_picker = gtk::Box::new(Orientation::Horizontal, 4);
    let mut shape_buttons = Vec::new();
    let mut first_shape: Option<gtk::ToggleButton> = None;
    for kind in ShapeKind::ALL {
        let button = gtk::ToggleButton::new();
        let image = gtk::Image::from_icon_name(kind.icon());
        image.set_pixel_size(17);
        button.set_child(Some(&image));
        button.set_tooltip_text(Some(kind.label()));
        button.add_css_class("tool");
        button.set_focus_on_click(false);
        if let Some(first) = &first_shape {
            button.set_group(Some(first));
        } else {
            button.set_active(true);
            first_shape = Some(button.clone());
        }
        shape_picker.append(&button);
        shape_buttons.push((button, kind));
    }
    // Fill toggle: shapes are drawn as outlines unless this is on.
    let shape_fill = gtk::ToggleButton::new();
    let fill_icon = gtk::Image::from_icon_name("sumi-fill-symbolic");
    fill_icon.set_pixel_size(17);
    shape_fill.set_child(Some(&fill_icon));
    shape_fill.set_tooltip_text(Some("図形を塗りつぶす"));
    shape_fill.add_css_class("tool");
    shape_fill.set_focus_on_click(false);
    shape_picker.append(&separator());
    shape_picker.append(&shape_fill);

    shape_picker.set_visible(false);
    root.append(&shape_picker);

    let pen_palette = gtk::Box::new(Orientation::Horizontal, 6);
    let highlight_palette = gtk::Box::new(Orientation::Horizontal, 6);
    let mut swatches = Vec::new();
    for (index, (name, color)) in PEN_COLORS.iter().enumerate() {
        let button = make_swatch(&format!("p{index}"), color);
        pen_palette.append(&button);
        swatches.push((button, color.to_string(), false));
        let _ = name;
    }
    for (index, (name, color)) in HIGHLIGHT_COLORS.iter().enumerate() {
        let button = make_swatch(&format!("h{index}"), color);
        highlight_palette.append(&button);
        swatches.push((button, color.to_string(), true));
        let _ = name;
    }
    highlight_palette.set_visible(false);

    // Quick presets: a tap applies the colour and width, a right click stores
    // the ones in use now.
    let mut presets = Vec::new();
    for index in 0..crate::model::PRESET_SLOTS {
        let button = gtk::Button::new();
        button.add_css_class("preset");
        button.set_size_request(21, 21);
        button.set_valign(gtk::Align::Center);
        button.set_focus_on_click(false);
        let class = format!("sumi-preset-{index}");
        button.add_css_class(&class);
        let provider = gtk::CssProvider::new();
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        root.append(&button);
        presets.push(PresetButton {
            button,
            provider,
            class,
        });
    }
    root.append(&separator());

    let palette = gtk::Box::new(Orientation::Horizontal, 0);
    palette.append(&pen_palette);
    palette.append(&highlight_palette);
    let custom_color = gtk::Button::new();
    custom_color.add_css_class("swatch");
    custom_color.set_child(Some(&gtk::Image::from_icon_name("color-select-symbolic")));
    custom_color.set_tooltip_text(Some("色を選択"));
    custom_color.set_focus_on_click(false);
    custom_color.set_size_request(21, 21);
    custom_color.set_valign(gtk::Align::Center);
    custom_color.add_css_class("sumi-custom-color");
    let custom_provider = gtk::CssProvider::new();
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &custom_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    palette.append(&custom_color);
    root.append(&palette);
    root.append(&separator());

    let size = gtk::Scale::with_range(Orientation::Horizontal, 0.8, 14.0, 0.1);
    size.set_draw_value(false);
    size.set_size_request(88, -1);
    size.set_valign(gtk::Align::Center);
    size.add_css_class("sumi-size");
    let size_value = gtk::Label::new(Some("3.2"));
    size_value.add_css_class("sumi-size-value");
    size_value.set_width_chars(3);
    root.append(&size);
    root.append(&size_value);

    Toolbar {
        root,
        pen,
        highlighter,
        eraser,
        shape,
        select,
        hand,
        shape_picker,
        shape_buttons,
        shape_fill,
        palette,
        pen_palette,
        highlight_palette,
        size,
        size_value,
        swatches,
        presets,
        custom_color,
        custom_provider,
    }
}

fn tool_button(icon: &str, tooltip: &str) -> gtk::ToggleButton {
    let button = gtk::ToggleButton::new();
    let image = gtk::Image::from_icon_name(icon);
    image.set_pixel_size(19);
    button.set_child(Some(&image));
    button.set_tooltip_text(Some(tooltip));
    button.add_css_class("tool");
    button.set_focus_on_click(false);
    button
}

fn palette_applies_to(tool: Tool, highlighter: bool) -> bool {
    if highlighter {
        tool == Tool::Highlighter
    } else {
        matches!(tool, Tool::Pen | Tool::Shape)
    }
}

fn make_swatch(id: &str, color: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("swatch");
    button.set_tooltip_text(Some(color));
    button.set_focus_on_click(false);
    button.set_size_request(21, 21);
    button.set_valign(gtk::Align::Center);

    let class = format!("swatch-{id}");
    button.add_css_class(&class);
    if let Some(display) = gdk::Display::default() {
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&format!("button.{class} {{ background-color: {color}; }}"));
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    button
}

fn separator() -> gtk::Separator {
    let sep = gtk::Separator::new(Orientation::Vertical);
    sep.set_margin_top(4);
    sep.set_margin_bottom(4);
    sep.set_margin_start(2);
    sep.set_margin_end(2);
    sep
}

fn build_page_pill() -> (gtk::Box, gtk::Button, gtk::Button, gtk::Button, gtk::Button) {
    let pill = gtk::Box::new(Orientation::Horizontal, 2);
    pill.add_css_class("sumi-pill");

    let prev = gtk::Button::from_icon_name("go-up-symbolic");
    prev.set_tooltip_text(Some("前のページ"));
    prev.add_css_class("flat");
    let next = gtk::Button::from_icon_name("go-down-symbolic");
    next.set_tooltip_text(Some("次のページ"));
    next.add_css_class("flat");

    // The page count doubles as the button that opens the page menu.
    let label = gtk::Button::with_label("1 / 1");
    label.set_tooltip_text(Some("ページ一覧と用紙"));
    label.add_css_class("flat");
    label.add_css_class("sumi-pill-label");
    label.set_size_request(58, -1);

    let add = gtk::Button::from_icon_name("list-add-symbolic");
    add.set_tooltip_text(Some("ページを追加"));
    add.add_css_class("flat");

    pill.append(&prev);
    pill.append(&label);
    pill.append(&next);
    pill.append(&separator());
    pill.append(&add);
    (pill, label, prev, next, add)
}

fn build_zoom_pill() -> (gtk::Box, gtk::Button) {
    let pill = gtk::Box::new(Orientation::Horizontal, 2);
    pill.add_css_class("sumi-pill");

    let minus = gtk::Button::from_icon_name("zoom-out-symbolic");
    minus.set_tooltip_text(Some("縮小"));
    minus.add_css_class("flat");
    let label = gtk::Button::with_label("100%");
    label.set_tooltip_text(Some("100%に戻す"));
    label.add_css_class("flat");
    label.add_css_class("sumi-zoom-label");
    let plus = gtk::Button::from_icon_name("zoom-in-symbolic");
    plus.set_tooltip_text(Some("拡大"));
    plus.add_css_class("flat");
    let fit = gtk::Button::from_icon_name("zoom-fit-best-symbolic");
    fit.set_tooltip_text(Some("全体を表示"));
    fit.add_css_class("flat");

    pill.append(&minus);
    pill.append(&label);
    pill.append(&plus);
    pill.append(&separator());
    pill.append(&fit);
    (pill, label)
}

impl App {
    fn wire(self: &Rc<Self>) {
        // Canvas -> app.
        {
            let weak = Rc::downgrade(self);
            let weak_view = Rc::downgrade(self);
            self.canvas.set_callbacks(
                move || {
                    if let Some(app) = weak.upgrade() {
                        // Row and header updates read the note in place; the
                        // save reads it again when it runs, so a stroke never
                        // clones the whole note.
                        app.canvas.with_note(|note| app.update_row(note));
                        app.mark_dirty();
                    }
                },
                move |info| {
                    if let Some(app) = weak_view.upgrade() {
                        app.update_view(info);
                    }
                },
            );
        }

        // Tools.
        for (tool, button) in [
            (Tool::Pen, self.toolbar.pen.clone()),
            (Tool::Highlighter, self.toolbar.highlighter.clone()),
            (Tool::Eraser, self.toolbar.eraser.clone()),
            (Tool::Select, self.toolbar.select.clone()),
            (Tool::Hand, self.toolbar.hand.clone()),
            (Tool::Shape, self.toolbar.shape.clone()),
        ] {
            let weak = Rc::downgrade(self);
            button.connect_toggled(move |button| {
                if button.is_active() {
                    if let Some(app) = weak.upgrade() {
                        app.apply_tool(tool);
                    }
                }
            });
        }

        // Shape picker: choosing a shape keeps the shape tool active.
        for (button, kind) in &self.toolbar.shape_buttons {
            let weak = Rc::downgrade(self);
            let kind = *kind;
            button.connect_toggled(move |button| {
                if !button.is_active() {
                    return;
                }
                if let Some(app) = weak.upgrade() {
                    app.state.borrow_mut().shape_kind = kind;
                    app.canvas.set_shape_kind(kind);
                    app.persist_tool_settings();
                    app.canvas.area.grab_focus();
                }
            });
        }

        {
            let weak = Rc::downgrade(self);
            self.toolbar.shape_fill.connect_toggled(move |button| {
                if let Some(app) = weak.upgrade() {
                    let on = button.is_active();
                    app.state.borrow_mut().shape_filled = on;
                    app.canvas.set_shape_filled(on);
                    app.persist_tool_settings();
                }
            });
        }

        // Presets: a tap applies, a right click stores the current pen.
        for (index, preset) in self.toolbar.presets.iter().enumerate() {
            let weak = Rc::downgrade(self);
            preset.button.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.apply_preset(index);
                }
            });
            let weak = Rc::downgrade(self);
            let button = preset.button.clone();
            let right_click = gtk::GestureClick::new();
            right_click.set_button(gdk::BUTTON_SECONDARY);
            right_click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let Some(app) = weak.upgrade() {
                    app.store_preset(index);
                }
            });
            button.add_controller(right_click);
        }
        {
            let weak = Rc::downgrade(self);
            self.toolbar.custom_color.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.choose_custom_color();
                }
            });
        }

        // Palette.
        for (button, color, highlighter) in &self.toolbar.swatches {
            let weak = Rc::downgrade(self);
            let color = color.clone();
            let highlighter = *highlighter;
            button.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.choose_color(&color, highlighter);
                }
            });
        }

        {
            let weak = Rc::downgrade(self);
            self.toolbar.size.connect_value_changed(move |scale| {
                if let Some(app) = weak.upgrade() {
                    if app.state.borrow().adjusting {
                        return;
                    }
                    let value = scale.value();
                    let tool = app.state.borrow().active_tool;
                    {
                        let mut st = app.state.borrow_mut();
                        match tool {
                            Tool::Pen | Tool::Shape => st.pen_size = value,
                            Tool::Highlighter => st.highlighter_size = value,
                            Tool::Eraser => st.eraser_size = value,
                            Tool::Select | Tool::Hand => {}
                        }
                    }
                    app.persist_tool_settings();
                    match tool {
                        Tool::Pen | Tool::Shape => app.canvas.set_pen_size(value),
                        Tool::Highlighter => app.canvas.set_highlighter_size(value),
                        Tool::Eraser => app.canvas.set_eraser_size(value),
                        Tool::Select | Tool::Hand => {}
                    }
                    app.toolbar.size_value.set_text(&format!("{value:.1}"));
                }
            });
        }

        // Undo / redo.
        {
            let weak = Rc::downgrade(self);
            self.undo_btn.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.canvas.undo();
                    app.canvas.area.grab_focus();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.redo_btn.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.canvas.redo();
                    app.canvas.area.grab_focus();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.save_btn.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.save_now();
                    app.canvas.area.grab_focus();
                }
            });
        }

        // Page controls.
        {
            let weak = Rc::downgrade(self);
            self.prev_btn.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.canvas.step_page(-1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.next_btn.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.canvas.step_page(1);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.add_page_btn.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.canvas.add_page();
                    app.canvas.area.grab_focus();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let anchor = self.page_label.clone();
            self.page_label.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.show_page_menu(&anchor);
                }
            });
        }

        // Zoom controls.
        {
            let weak = Rc::downgrade(self);
            self.zoom_label.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.canvas.zoom_reset();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.zoom_pill
                .first_child()
                .and_then(|w| w.next_sibling())
                .map(|_| ());
            // The three zoom buttons are wired by walking the pill's children.
            let mut child = self.zoom_pill.first_child();
            let mut index = 0;
            while let Some(widget) = child {
                if let Some(button) = widget.downcast_ref::<gtk::Button>() {
                    let weak = weak.clone();
                    match index {
                        0 => {
                            button.connect_clicked(move |_| {
                                if let Some(app) = weak.upgrade() {
                                    app.canvas.zoom_out();
                                }
                            });
                        }
                        2 => {
                            button.connect_clicked(move |_| {
                                if let Some(app) = weak.upgrade() {
                                    app.canvas.zoom_in();
                                }
                            });
                        }
                        4 => {
                            button.connect_clicked(move |_| {
                                if let Some(app) = weak.upgrade() {
                                    app.canvas.fit();
                                }
                            });
                        }
                        _ => {}
                    }
                }
                child = widget.next_sibling();
                index += 1;
            }
        }

        // Search filter.
        {
            let weak = Rc::downgrade(self);
            self.search.connect_search_changed(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.refresh_list();
                }
            });
        }

        // Sidebar selection.
        {
            let weak = Rc::downgrade(self);
            self.note_list.connect_row_selected(move |_, row| {
                let Some(row) = row else { return };
                let Some(app) = weak.upgrade() else { return };
                if app.state.borrow().rebuilding {
                    return;
                }
                let index = row.index();
                if index < 0 {
                    return;
                }
                let id = app.state.borrow().displayed.get(index as usize).cloned();
                if let Some(id) = id {
                    if app.state.borrow().active_id.as_deref() == Some(id.as_str()) {
                        return;
                    }
                    app.select_note(&id);
                }
            });
        }

        // Sidebar toggle.
        {
            let weak = Rc::downgrade(self);
            self.sidebar_toggle.connect_toggled(move |button| {
                if let Some(app) = weak.upgrade() {
                    if app.state.borrow().syncing_toggle {
                        return;
                    }
                    app.split.set_show_sidebar(button.is_active());
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let toggle = self.sidebar_toggle.clone();
            self.split.connect_show_sidebar_notify(move |split| {
                let Some(app) = weak.upgrade() else { return };
                {
                    let mut st = app.state.borrow_mut();
                    if st.syncing_toggle {
                        return;
                    }
                    st.syncing_toggle = true;
                }
                toggle.set_active(split.shows_sidebar());
                if let Some(app) = weak.upgrade() {
                    app.state.borrow_mut().syncing_toggle = false;
                }
            });
        }

        // Menus.
        self.build_add_menu();
        self.build_content_menu();
        self.build_empty_page();

        // The sidebar speaks in relative times, so keep them moving while the
        // window stays open rather than only on the next edit.
        {
            let weak = Rc::downgrade(self);
            glib::timeout_add_seconds_local(30, move || {
                let Some(app) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                app.refresh_times();
                glib::ControlFlow::Continue
            });
        }

        // Window close saves pending changes.
        {
            let weak = Rc::downgrade(self);
            self.window.connect_close_request(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.flush_saves_and_wait();
                    app.remember_view();
                }
                glib::Propagation::Proceed
            });
        }

        // Backstop: normally the debounced save has already written everything.
        // Manual save, note switching, and window close flush immediately too.
        {
            let weak = Rc::downgrade(self);
            glib::timeout_add_seconds_local(AUTOSAVE_SECONDS, move || {
                if let Some(app) = weak.upgrade() {
                    app.flush_saves();
                }
                glib::ControlFlow::Continue
            });
        }

        self.wire_shortcuts();
        self.wire_tool_wheel();
        // Start with the tool the settings remembered, not always the pen.
        let tool = self.state.borrow().active_tool;
        self.activate_tool(tool);
        self.reload();
    }

    fn wire_tool_wheel(self: &Rc<Self>) {
        for item in &self.wheel.buttons {
            let weak = Rc::downgrade(self);
            let action = item.action;
            item.button.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    if crate::canvas::input_debug_enabled() {
                        crate::canvas::input_debug_log("[sumi:wheel] item clicked");
                    }
                    app.run_wheel_action(action);
                    app.wheel.close();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.wheel.center.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.wheel.close();
                    app.canvas.area.grab_focus();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let position = self.wheel.position.clone();
            let click = gtk::GestureClick::new();
            // Close only on release. Closing on press can cancel the release
            // that GtkButton needs in order to emit `clicked`, making wheel
            // items appear unresponsive.
            click.connect_released(move |_, _, x, y| {
                let (px, py) = position.get();
                let inside = x >= px
                    && x <= px + WHEEL_SIZE as f64
                    && y >= py
                    && y <= py + WHEEL_SIZE as f64;
                if !inside {
                    if let Some(app) = weak.upgrade() {
                        app.wheel.close();
                        app.canvas.area.grab_focus();
                    }
                }
            });
            self.wheel.root.add_controller(click);
        }
    }

    fn open_tool_wheel(self: &Rc<Self>) {
        let (x, y) = self.canvas.pointer_position();
        let width = self.canvas.area.width() as f64;
        let height = self.canvas.area.height() as f64;
        let active = self.state.borrow().active_tool;
        self.wheel.set_active_tool(active);
        self.wheel.open(x, y, width, height);
        self.canvas.area.grab_focus();
        if crate::canvas::input_debug_enabled() {
            crate::canvas::input_debug_log(&format!(
                "[sumi:wheel] open x={x:.1} y={y:.1} area={width:.1}x{height:.1} visible={}",
                self.wheel.is_open()
            ));
        }
    }

    fn run_wheel_action(self: &Rc<Self>, action: WheelAction) {
        match action {
            WheelAction::Tool(tool) => self.activate_tool(tool),
            WheelAction::Undo => {
                if !self.canvas.undo() {
                    self.toast("元に戻す操作はありません");
                }
            }
            WheelAction::Redo => {
                if !self.canvas.redo() {
                    self.toast("やり直す操作はありません");
                }
            }
        }
        self.canvas.area.grab_focus();
    }

    fn wire_shortcuts(self: &Rc<Self>) {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        // Lenovo Tab Pen Plus reports its single button as Ctrl+1..Ctrl+6
        // through a virtual keyboard. Use those as an eraser toggle.
        let pen_button_key: Rc<Cell<Option<gdk::Key>>> = Rc::new(Cell::new(None));
        let pen_button_last: Rc<Cell<Option<std::time::Instant>>> = Rc::new(Cell::new(None));
        {
            let weak = Rc::downgrade(self);
            let pen_button_key = pen_button_key.clone();
            let pen_button_last = pen_button_last.clone();
            keys.connect_key_pressed(move |controller, key, _, mods| {
                let Some(app) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if text_focus(&app.window) {
                    return glib::Propagation::Proceed;
                }
                if crate::canvas::input_debug_enabled() {
                    let device = controller
                        .current_event_device()
                        .map(|device| device.name().to_string());
                    crate::canvas::input_debug_log(&format!(
                        "[sumi:input] key_pressed key={key:?} mods={mods:?} device={device:?}"
                    ));
                }
                let from_stylus = controller
                    .current_event_device()
                    .map(|device| crate::canvas::device_looks_like_stylus(&device))
                    .unwrap_or(false);
                if from_stylus {
                    // Bluetooth pens may send their buttons as keyboard keys.
                    app.canvas.stylus_key_down(key.into_glib());
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Escape {
                    if app.wheel.is_open() {
                        app.wheel.close();
                    }
                    app.canvas.clear_selection();
                    app.canvas.area.grab_focus();
                    return glib::Propagation::Stop;
                }

                let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);

                // The tbpen-buttons bridge (and some pen firmwares) sends
                // Ctrl+1/4/5/6. 1/4 are one short press (the bridge may send
                // both, or alternate), 5 = double press, 6 = long press.
                if ctrl {
                    match key {
                        gdk::Key::_1 | gdk::Key::_4 => {
                            pen_button_key.set(Some(key));
                            // A single physical press can produce more than one
                            // synthetic key. Collapse that burst into one toggle.
                            if let Some(last) = pen_button_last.get() {
                                if last.elapsed() < Duration::from_millis(500) {
                                    if crate::canvas::input_debug_enabled() {
                                        crate::canvas::input_debug_log(
                                            "[sumi:pen] duplicate key ignored",
                                        );
                                    }
                                    return glib::Propagation::Stop;
                                }
                            }
                            pen_button_last.set(Some(std::time::Instant::now()));
                            let active = app.state.borrow().active_tool;
                            let restore = app.state.borrow().last_non_eraser;
                            if crate::canvas::input_debug_enabled() {
                                crate::canvas::input_debug_log(&format!(
                                    "[sumi:pen] key={key:?} active={active:?} restore={restore:?}"
                                ));
                            }
                            if active == Tool::Eraser {
                                app.activate_tool(restore);
                            } else {
                                app.activate_tool(Tool::Eraser);
                            }
                            return glib::Propagation::Stop;
                        }
                        gdk::Key::_5 | gdk::Key::_6 => {
                            // 0x0C0601 (double press) is forwarded as Ctrl+5,
                            // and long press as Ctrl+6. Both open the wheel.
                            pen_button_key.set(Some(key));
                            app.open_tool_wheel();
                            return glib::Propagation::Stop;
                        }
                        _ => {}
                    }
                }

                if key == gdk::Key::space && !ctrl {
                    app.canvas.set_space_down(true);
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::Shift_L | gdk::Key::Shift_R) {
                    // Shift makes the shape tool snap; other handlers still see it.
                    app.canvas.set_shift_down(true);
                }
                if ctrl && (key == gdk::Key::s || key == gdk::Key::S) {
                    app.save_now();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::c || key == gdk::Key::C) {
                    app.canvas.copy_selection();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::x || key == gdk::Key::X) {
                    app.canvas.cut_selection();
                    app.canvas.area.grab_focus();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::v || key == gdk::Key::V) {
                    if app.state.borrow().active_tool != Tool::Select {
                        app.activate_tool(Tool::Select);
                    }
                    app.canvas.paste_clipboard();
                    app.canvas.area.grab_focus();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::a || key == gdk::Key::A) {
                    if app.state.borrow().active_tool == Tool::Select {
                        app.canvas.select_all();
                        app.canvas.area.grab_focus();
                        return glib::Propagation::Stop;
                    }
                }
                if key == gdk::Key::Delete || key == gdk::Key::BackSpace {
                    if app.canvas.delete_selection() {
                        app.canvas.area.grab_focus();
                        return glib::Propagation::Stop;
                    }
                }
                if ctrl && (key == gdk::Key::z || key == gdk::Key::Z) {
                    if shift {
                        app.canvas.redo();
                    } else {
                        app.canvas.undo();
                    }
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::y || key == gdk::Key::Y) {
                    app.canvas.redo();
                    return glib::Propagation::Stop;
                }
                if ctrl && (key == gdk::Key::equal || key == gdk::Key::plus) {
                    app.canvas.zoom_in();
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::minus {
                    app.canvas.zoom_out();
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::_0 {
                    app.canvas.zoom_reset();
                    return glib::Propagation::Stop;
                }
                if !ctrl && key == gdk::Key::Page_Up {
                    app.canvas.step_page(-1);
                    return glib::Propagation::Stop;
                }
                if !ctrl && key == gdk::Key::Page_Down {
                    app.canvas.step_page(1);
                    return glib::Propagation::Stop;
                }
                if !ctrl {
                    let tool = match key {
                        gdk::Key::_1 => Some(Tool::Pen),
                        gdk::Key::_2 => Some(Tool::Highlighter),
                        gdk::Key::_3 => Some(Tool::Eraser),
                        gdk::Key::_4 => Some(Tool::Hand),
                        gdk::Key::_5 => Some(Tool::Select),
                        gdk::Key::_6 => Some(Tool::Shape),
                        _ => None,
                    };
                    if let Some(tool) = tool {
                        app.activate_tool(tool);
                        return glib::Propagation::Stop;
                    }
                    if key == gdk::Key::f || key == gdk::Key::F {
                        app.canvas.fit();
                        return glib::Propagation::Stop;
                    }
                    if key == gdk::Key::w || key == gdk::Key::W {
                        app.open_tool_wheel();
                        return glib::Propagation::Stop;
                    }
                }
                glib::Propagation::Proceed
            });
        }
        {
            let weak = Rc::downgrade(self);
            let pen_button_key = pen_button_key.clone();
            keys.connect_key_released(move |controller, key, _, mods| {
                if crate::canvas::input_debug_enabled() {
                    let device = controller
                        .current_event_device()
                        .map(|device| device.name().to_string());
                    crate::canvas::input_debug_log(&format!(
                        "[sumi:input] key_released key={key:?} mods={mods:?} device={device:?}"
                    ));
                }
                let Some(app) = weak.upgrade() else {
                    return;
                };
                if pen_button_key.get() == Some(key) {
                    pen_button_key.set(None);
                }
                let key_code = key.into_glib();
                let from_stylus = controller
                    .current_event_device()
                    .map(|device| crate::canvas::device_looks_like_stylus(&device))
                    .unwrap_or(false);
                if from_stylus || app.canvas.stylus_key_held(key_code) {
                    app.canvas.stylus_key_up(key_code);
                    return;
                }
                if key == gdk::Key::space {
                    app.canvas.set_space_down(false);
                }
                if matches!(key, gdk::Key::Shift_L | gdk::Key::Shift_R) {
                    app.canvas.set_shift_down(false);
                }
            });
        }
        self.window.add_controller(keys);

        // Some Bluetooth pens report their barrel buttons through a separate
        // mouse device. Catch those anywhere in the window, not only over the
        // canvas, and use them as temporary tool modifiers.
        {
            let weak = Rc::downgrade(self);
            let barrel = gtk::EventControllerLegacy::new();
            barrel.set_propagation_phase(gtk::PropagationPhase::Capture);
            barrel.connect_event(move |_, event| {
                if crate::canvas::input_debug_enabled() {
                    crate::canvas::log_input_event(event);
                }
                let kind = event.event_type();
                if kind != gdk::EventType::ButtonPress && kind != gdk::EventType::ButtonRelease {
                    return glib::Propagation::Proceed;
                }
                let Some(app) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                // The AES pen (source Pen or with a device tool) is handled by
                // the canvas. This path is for separate Bluetooth pen devices.
                let is_bt_pen = event.device_tool().is_none()
                    && event
                        .device()
                        .map(|device| {
                            device.source() != gdk::InputSource::Pen
                                && crate::canvas::device_looks_like_stylus(&device)
                        })
                        .unwrap_or(false);
                if !is_bt_pen {
                    return glib::Propagation::Proceed;
                }
                let Some(button) = event
                    .downcast_ref::<gdk::ButtonEvent>()
                    .map(|button| button.button())
                else {
                    return glib::Propagation::Proceed;
                };
                app.canvas
                    .stylus_mouse_button(button, kind == gdk::EventType::ButtonPress);
                glib::Propagation::Stop
            });
            self.window.add_controller(barrel);
        }
    }

    fn build_add_menu(self: &Rc<Self>) {
        let popover = gtk::Popover::new();
        popover.set_has_arrow(false);
        let body = gtk::Box::new(Orientation::Vertical, 2);
        body.add_css_class("sumi-menu");
        body.set_width_request(218);

        for (kind, title, subtitle) in [
            (
                NoteKind::Infinite,
                "無限キャンバス",
                "ページのない自由なノート",
            ),
            (NoteKind::Paged, "ページノート", "A4ページを重ねるノート"),
            (NoteKind::Pdf, "PDFを読み込む", "PDFに手書きして注釈"),
        ] {
            let button = menu_button(kind.icon(), title, subtitle);
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.create_kind(kind);
                }
            });
            body.append(&button);
        }
        popover.set_child(Some(&body));
        self.add_menu.set_popover(Some(&popover));
    }

    fn build_content_menu(self: &Rc<Self>) {
        let popover = gtk::Popover::new();
        popover.set_has_arrow(false);
        let body = gtk::Box::new(Orientation::Vertical, 2);
        body.add_css_class("sumi-menu");
        body.set_width_request(200);

        let save = menu_button("document-save-symbolic", "保存", "Ctrl+S");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            save.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.save_now();
                    app.canvas.area.grab_focus();
                }
            });
        }
        body.append(&save);

        let export = menu_button(
            "document-save-as-symbolic",
            "PDFに書き出す",
            "PDF形式で保存",
        );
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            export.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.export_pdf();
                }
            });
        }
        body.append(&export);

        let rename = menu_button("document-edit-symbolic", "名前を変更", "");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            rename.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    if let Some(id) = app.canvas.note_id() {
                        app.rename_note(&id);
                    }
                }
            });
        }
        body.append(&rename);

        let fit = menu_button("zoom-fit-best-symbolic", "全体を表示", "");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            fit.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.canvas.fit();
                }
            });
        }
        body.append(&fit);

        let touch_pan = {
            let on = self.state.borrow().touch_pan;
            let (button, state) =
                menu_toggle("input-tablet-symbolic", "1本指タッチ", touch_pan_state(on));
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    let on = !app.state.borrow().touch_pan;
                    app.state.borrow_mut().touch_pan = on;
                    app.canvas.set_touch_pan(on);
                    app.persist_tool_settings();
                    state.set_text(touch_pan_state(on));
                    app.canvas.area.grab_focus();
                }
            });
            button
        };
        body.append(&touch_pan);

        let eraser_mode = {
            let on = self.state.borrow().eraser_marker_only;
            let (button, state) = menu_toggle(
                "sumi-highlighter-symbolic",
                "消しゴムの範囲",
                eraser_mode_state(on),
            );
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    let on = !app.state.borrow().eraser_marker_only;
                    app.state.borrow_mut().eraser_marker_only = on;
                    app.canvas.set_eraser_marker_only(on);
                    app.persist_tool_settings();
                    state.set_text(eraser_mode_state(on));
                    app.canvas.area.grab_focus();
                }
            });
            button
        };
        body.append(&eraser_mode);

        body.append(&gtk::Separator::new(Orientation::Horizontal));

        let delete = menu_button("edit-delete-symbolic", "削除", "");
        delete.add_css_class("destructive-action");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            delete.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    if let Some(id) = app.canvas.note_id() {
                        app.delete_note(&id);
                    }
                }
            });
        }
        body.append(&delete);
        popover.set_child(Some(&body));
        self.content_menu.set_popover(Some(&popover));
    }

    fn build_empty_page(self: &Rc<Self>) {
        let page = adw::StatusPage::new();
        page.set_icon_name(Some(crate::APP_ID));
        page.set_title("何を書きますか？");
        page.set_description(Some(
            "手書きのための、軽いノート。データはこの端末にだけ保存されます。",
        ));

        let cards = gtk::Box::new(Orientation::Horizontal, 14);
        cards.set_homogeneous(true);
        cards.set_halign(gtk::Align::Center);
        cards.set_margin_top(22);
        cards.add_css_class("sumi-empty");

        for (kind, title, desc) in [
            (NoteKind::Infinite, "無限キャンバス", "どこまでも書ける"),
            (NoteKind::Paged, "ページノート", "ページを重ねる"),
            (NoteKind::Pdf, "PDFに注釈", "読み込んで手書き"),
        ] {
            let button = gtk::Button::new();
            button.add_css_class("create-card");
            let body = gtk::Box::new(Orientation::Vertical, 7);
            body.set_margin_top(18);
            body.set_margin_bottom(18);
            body.set_margin_start(18);
            body.set_margin_end(18);
            let icon = gtk::Image::from_icon_name(kind.icon());
            icon.set_pixel_size(30);
            icon.set_margin_bottom(2);
            let label = gtk::Label::new(Some(title));
            label.add_css_class("create-title");
            let desc = gtk::Label::new(Some(desc));
            desc.add_css_class("create-desc");
            body.append(&icon);
            body.append(&label);
            body.append(&desc);
            button.set_child(Some(&body));
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.create_kind(kind);
                }
            });
            cards.append(&button);
        }
        page.set_child(Some(&cards));
        self.stack.add_named(&page, Some("empty"));
        self.stack.set_visible_child_name("empty");
    }

    fn reload(self: &Rc<Self>) {
        let metas = self.store.borrow().list();
        match metas {
            Ok(metas) => {
                self.state.borrow_mut().metas = metas;
                self.refresh_list();
                let first = self.state.borrow().metas.first().map(|m| m.id.clone());
                if let Some(id) = first {
                    self.select_note(&id);
                } else {
                    self.show_empty();
                }
            }
            Err(error) => self.toast(&error),
        }
    }

    fn refresh_list(self: &Rc<Self>) {
        let query = self.search.text().to_string().to_lowercase();
        let shown: Vec<NoteMeta> = self
            .state
            .borrow()
            .metas
            .iter()
            .filter(|m| query.is_empty() || m.title.to_lowercase().contains(&query))
            .cloned()
            .collect();

        // Rebuild the rows only when the visible list actually changed. Edits
        // to a note go through `update_row`, so most refreshes are no-ops.
        let unchanged = {
            let st = self.state.borrow();
            st.displayed.len() == shown.len()
                && st
                    .displayed
                    .iter()
                    .zip(&shown)
                    .all(|(id, meta)| id == &meta.id)
                && st.rows.len() == shown.len()
        };
        if unchanged {
            // The rows are fine; only the highlighted one may have moved.
            self.sync_list_selection();
            return;
        }

        {
            let mut st = self.state.borrow_mut();
            st.rebuilding = true;
            st.displayed = shown.iter().map(|m| m.id.clone()).collect();
            st.rows.clear();
        }

        while let Some(child) = self.note_list.first_child() {
            self.note_list.remove(&child);
        }

        for meta in &shown {
            let (row, title, subtitle) = build_note_row(meta);
            self.note_list.append(&row);
            // Right-clicking a row offers the actions for that note, whether or
            // not it is the one on screen.
            let right = gtk::GestureClick::new();
            right.set_button(gdk::BUTTON_SECONDARY);
            {
                let weak = Rc::downgrade(self);
                let row = row.clone();
                let id = meta.id.clone();
                right.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    if let Some(app) = weak.upgrade() {
                        app.show_note_menu(&id, &row, x, y);
                    }
                });
            }
            row.add_controller(right);
            self.state
                .borrow_mut()
                .rows
                .insert(meta.id.clone(), RowWidgets { title, subtitle });
        }

        self.sync_list_selection();
        self.state.borrow_mut().rebuilding = false;
    }

    /// Highlight the active note's row without rebuilding the list.
    fn sync_list_selection(&self) {
        let active = self.state.borrow().active_id.clone();
        let Some(active) = active else {
            return;
        };
        let index = self
            .state
            .borrow()
            .displayed
            .iter()
            .position(|id| id == &active);
        if let Some(row) = index.and_then(|i| self.note_list.row_at_index(i as i32)) {
            if self.note_list.selected_row().as_ref() != Some(&row) {
                self.note_list.select_row(Some(&row));
            }
        }
    }

    fn select_note(self: &Rc<Self>, id: &str) {
        if self.state.borrow().active_id.as_deref() == Some(id) && self.canvas.has_note() {
            return;
        }
        self.flush_saves_and_wait();
        let loaded = self.store.borrow().load(id);
        match loaded {
            Ok(note) => self.open_note(note),
            Err(error) => self.toast(&error),
        }
    }

    fn open_note(self: &Rc<Self>, note: Note) {
        // Whatever the note on screen was showing is about to be replaced, so
        // store its camera first; this covers every way a note is opened.
        self.remember_view();
        let pdf = if note.kind == NoteKind::Pdf {
            note.pdf_file.as_ref().and_then(|name| {
                let path = self.store.borrow().pdf_path(name);
                PdfDoc::open(&path).ok()
            })
        } else {
            None
        };
        if note.kind == NoteKind::Pdf && pdf.is_none() {
            self.toast("PDFを読み込めません。白紙のページとして開きます。");
        }

        {
            let mut st = self.state.borrow_mut();
            st.active_id = Some(note.id.clone());
            st.active_kind = Some(note.kind);
        }
        self.canvas.set_note(Some(note.clone()), pdf);
        // Land where the note was left, and only fit when it has no view yet.
        if let Some(view) = self.store.borrow().load_view(&note.id) {
            self.canvas.set_view_camera(view.tx, view.ty, view.zoom);
        }
        self.update_header(&note);
        self.update_view(self.canvas.view_info());
        self.stack.set_visible_child_name("canvas");
        self.content_menu.set_sensitive(true);
        self.refresh_list();
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
        self.canvas.area.grab_focus();
    }

    fn create_kind(self: &Rc<Self>, kind: NoteKind) {
        if kind == NoteKind::Pdf {
            self.import_pdf();
            return;
        }
        self.flush_saves_and_wait();
        let title = match kind {
            NoteKind::Infinite => "無題の無限ノート",
            NoteKind::Paged => "無題のページノート",
            NoteKind::Pdf => "",
        };
        let note = Note::new(kind, title);
        if let Err(error) = self.store.borrow().save_all(&note) {
            self.toast(&error);
            return;
        }
        self.state.borrow_mut().metas.insert(0, note.meta());
        self.state.borrow_mut().active_id = Some(note.id.clone());
        self.open_note(note);
    }

    fn import_pdf(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("PDFを読み込む")
            .modal(true)
            .accept_label("読み込む")
            .build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("PDF"));
        filter.add_mime_type("application/pdf");
        filter.add_pattern("*.pdf");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));
        dialog.set_default_filter(Some(&filter));

        let weak = Rc::downgrade(self);
        dialog.open(
            Some(&self.window),
            None::<&gio::Cancellable>,
            move |result| {
                let Some(app) = weak.upgrade() else { return };
                let Ok(file) = result else { return };
                let Some(path) = file.path() else {
                    app.toast("ファイルを読み込めません");
                    return;
                };
                app.window.set_cursor_from_name(Some("wait"));
                // Reading the page sizes of a big PDF takes long enough that the
                // busy cursor should be on screen first.
                let busy = app.clone();
                glib::idle_add_local_once(move || busy.import_pdf_file(path));
            },
        );
    }

    /// Read a chosen PDF into a new note. Runs from an idle callback so the
    /// window can show the busy cursor while a large file is parsed.
    fn import_pdf_file(self: &Rc<Self>, path: PathBuf) {
        let inspected = pdf::inspect(&path);
        self.window.set_cursor_from_name(None);
        let (_count, sizes) = match inspected {
            Ok(value) => value,
            Err(error) => {
                self.toast(&error);
                return;
            }
        };
        self.flush_saves_and_wait();
        let title = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("PDFノート")
            .to_string();
        let mut note = Note::from_pdf(title, sizes);
        match self.store.borrow().import_pdf(&note.id, &path) {
            Ok(name) => note.pdf_file = Some(name),
            Err(error) => {
                self.toast(&error);
                return;
            }
        }
        if let Err(error) = self.store.borrow().save_all(&note) {
            self.toast(&error);
            return;
        }
        self.state.borrow_mut().metas.insert(0, note.meta());
        self.state.borrow_mut().active_id = Some(note.id.clone());
        self.open_note(note);
    }

    fn export_pdf(self: &Rc<Self>) {
        if let Some(note) = self.canvas.note() {
            self.export_note_pdf(note);
        }
    }

    /// Write out one note, open or not.
    fn export_note(self: &Rc<Self>, id: &str) {
        if self.canvas.note_id().as_deref() == Some(id) {
            self.export_pdf();
            return;
        }
        match self.store.borrow().load(id) {
            Ok(note) => self.export_note_pdf(note),
            Err(error) => self.toast(&error),
        }
    }

    fn export_note_pdf(self: &Rc<Self>, note: Note) {
        let dialog = gtk::FileDialog::builder()
            .title("PDFに書き出す")
            .modal(true)
            .accept_label("書き出す")
            .initial_name(format!("{}.pdf", safe_file_stem(&note.title)))
            .build();
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("PDF"));
        filter.add_mime_type("application/pdf");
        filter.add_pattern("*.pdf");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        dialog.set_filters(Some(&filters));
        dialog.set_default_filter(Some(&filter));

        let weak = Rc::downgrade(self);
        dialog.save(
            Some(&self.window),
            None::<&gio::Cancellable>,
            move |result| {
                let Some(app) = weak.upgrade() else { return };
                let Ok(file) = result else { return };
                let Some(mut path) = file.path() else {
                    app.toast("保存先を決められません");
                    return;
                };
                let has_pdf_extension = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| ext.eq_ignore_ascii_case("pdf"))
                    .unwrap_or(false);
                if !has_pdf_extension {
                    path.set_extension("pdf");
                }

                // Imported PDF pages become the background of their export.
                let pdf = if note.kind == NoteKind::Pdf {
                    note.pdf_file.as_ref().and_then(|name| {
                        let source = app.store.borrow().pdf_path(name);
                        PdfDoc::open(&source).ok()
                    })
                } else {
                    None
                };

                app.window.set_cursor_from_name(Some("wait"));
                // Writing a long note out blocks the main loop, so let the busy
                // cursor reach the screen before the work starts.
                let busy = app.clone();
                glib::idle_add_local_once(move || {
                    busy.window.set_cursor_from_name(Some("wait"));
                    let result = crate::export::export(&note, pdf.as_ref(), &path);
                    busy.window.set_cursor_from_name(None);
                    match result {
                        Ok(count) => busy.toast(&format!("{count}ページをPDFに書き出しました")),
                        Err(error) => busy.toast(&error),
                    }
                });
            },
        );
    }

    /// The page list and the paper choices for the page on screen, opened from
    /// the page count in the top-left pill.
    fn show_page_menu(self: &Rc<Self>, anchor: &gtk::Button) {
        let Some((current, pattern, size, count)) = self.canvas.page_paper() else {
            return;
        };
        let popover = gtk::Popover::new();
        popover.set_parent(anchor);
        popover.set_has_arrow(false);
        popover.connect_closed(|popover| popover.unparent());

        let body = gtk::Box::new(Orientation::Vertical, 2);
        body.add_css_class("sumi-menu");
        body.set_width_request(236);

        let heading = gtk::Label::new(Some(&format!("ページ {} / {}", current + 1, count)));
        heading.set_xalign(0.0);
        heading.add_css_class("menu-item-subtitle");
        heading.set_margin_start(10);
        heading.set_margin_top(4);
        heading.set_margin_bottom(4);
        body.append(&heading);

        // Every page as a number, so a long note can be jumped through without
        // scrolling to the sheet first.
        let numbers = gtk::FlowBox::new();
        numbers.set_selection_mode(gtk::SelectionMode::None);
        numbers.set_max_children_per_line(8);
        numbers.set_row_spacing(4);
        numbers.set_column_spacing(4);
        numbers.set_margin_start(8);
        numbers.set_margin_end(8);
        numbers.set_margin_top(2);
        numbers.set_margin_bottom(6);
        for index in 0..count {
            let number = chip(&format!("{}", index + 1), index == current);
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            number.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.canvas.goto_page(index);
                }
            });
            numbers.insert(&number, -1);
        }
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_max_content_height(168);
        scroll.set_propagate_natural_height(true);
        scroll.set_child(Some(&numbers));
        body.append(&scroll);

        body.append(&gtk::Separator::new(Orientation::Horizontal));

        // A row that acts on the page on screen once the menu has closed.
        macro_rules! row {
            ($icon:expr, $label:expr, $run:expr) => {{
                let button = menu_button($icon, $label, "");
                let weak = Rc::downgrade(self);
                let pop = popover.downgrade();
                let run: fn(&App) = $run;
                button.connect_clicked(move |_| {
                    if let Some(pop) = pop.upgrade() {
                        pop.popdown();
                    }
                    if let Some(app) = weak.upgrade() {
                        run(&app);
                    }
                });
                button
            }};
        }

        body.append(&row!(
            "list-add-symbolic",
            "上に白紙を挿入",
            |app: &App| {
                app.canvas.insert_page(true);
            }
        ));
        body.append(&row!(
            "list-add-symbolic",
            "下に白紙を挿入",
            |app: &App| {
                app.canvas.insert_page(false);
            }
        ));
        body.append(&row!(
            "edit-copy-symbolic",
            "このページを複製",
            |app: &App| {
                app.canvas.duplicate_page();
            }
        ));
        body.append(&row!("go-up-symbolic", "上へ移動", |app: &App| {
            app.canvas.move_page(-1);
        }));
        body.append(&row!("go-down-symbolic", "下へ移動", |app: &App| {
            app.canvas.move_page(1);
        }));
        if count > 1 {
            let delete = row!(
                "edit-delete-symbolic",
                "このページを削除",
                |app: &App| {
                    app.canvas.delete_page();
                }
            );
            delete.add_css_class("destructive-action");
            body.append(&delete);
        }

        body.append(&gtk::Separator::new(Orientation::Horizontal));

        let paper = chip_row("用紙");
        for choice in PaperPattern::ALL {
            let button = chip(choice.label(), choice == pattern);
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.canvas.set_page_paper(choice, size);
                }
            });
            paper.append(&button);
        }
        body.append(&paper);

        let sheet = chip_row("サイズ");
        for choice in PaperSize::ALL {
            let button = chip(choice.label(), choice == size);
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.canvas.set_page_paper(pattern, choice);
                }
            });
            sheet.append(&button);
        }
        body.append(&sheet);

        popover.set_child(Some(&body));
        popover.popup();
    }

    fn show_empty(self: &Rc<Self>) {
        {
            let mut st = self.state.borrow_mut();
            st.active_id = None;
            st.active_kind = None;
        }
        self.canvas.set_note(None, None);
        self.stack.set_visible_child_name("empty");
        self.window_title.set_title("Sumi");
        self.window_title.set_subtitle("ノートを選択してください");
        self.window.set_title(Some("Sumi"));
        self.content_menu.set_sensitive(false);
        self.toolbar.root.set_visible(false);
        self.page_pill.set_visible(false);
        self.zoom_pill.set_visible(false);
        self.undo_btn.set_sensitive(false);
        self.redo_btn.set_sensitive(false);
        self.save_btn.set_sensitive(false);
        self.note_list.unselect_all();
    }

    /// Store where the open note is being viewed, so reopening it lands on the
    /// same spot instead of jumping back to the start.
    fn remember_view(&self) {
        let Some(id) = self.canvas.note_id() else {
            return;
        };
        let (tx, ty, zoom) = self.canvas.view_camera();
        let view = SavedView { tx, ty, zoom };
        if let Err(error) = self.store.borrow().save_view(&id, &view) {
            eprintln!("[sumi:settings] {error}");
        }
    }

    /// Remember that the open note has unsaved changes, and (re)start the
    /// debounce so a burst of strokes is written as one save.
    fn mark_dirty(self: &Rc<Self>) {
        let Some(id) = self.canvas.note_id() else {
            return;
        };
        self.state.borrow_mut().pending.insert(id);
        self.refresh_save_state();
        self.schedule_autosave();
        // update_row reordered the metas; the rows follow here so the sidebar
        // looks the same way the next launch will.
        self.refresh_list();
    }

    /// Redraw the relative times in the sidebar without touching the rows.
    fn refresh_times(&self) {
        let times: Vec<(String, String)> = {
            let st = self.state.borrow();
            st.displayed
                .iter()
                .filter_map(|id| st.metas.iter().find(|m| &m.id == id))
                .map(|meta| (meta.id.clone(), subtitle_text(meta)))
                .collect()
        };
        let st = self.state.borrow();
        for (id, text) in times {
            if let Some(row) = st.rows.get(&id) {
                row.subtitle.set_text(&text);
            }
        }
    }

    /// Save a few seconds after the writing stops.
    fn schedule_autosave(self: &Rc<Self>) {
        if let Some(source) = self.autosave.take() {
            source.remove();
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_seconds_local_once(AUTOSAVE_DEBOUNCE_SECONDS, move || {
            if let Some(app) = weak.upgrade() {
                app.autosave.take();
                app.flush_saves();
            }
        });
        self.autosave.set(Some(source));
    }

    /// Whether the open note has changes that are not on disk yet.
    fn has_pending_changes(&self) -> bool {
        self.state
            .try_borrow()
            .map(|st| !st.pending.is_empty())
            .unwrap_or(false)
    }

    /// The save button only lights up when there is something to write, and the
    /// header marks the note as unsaved.
    fn refresh_save_state(&self) {
        let has_note = self
            .state
            .try_borrow()
            .map(|st| st.active_id.is_some())
            .unwrap_or(false);
        let dirty = self.has_pending_changes();
        self.set_save_sensitive(has_note && dirty);
        self.canvas.with_note(|note| self.update_header(note));
    }

    /// The save button follows the pending set, so the cached view state is
    /// kept in step with what the button actually shows.
    fn set_save_sensitive(&self, sensitive: bool) {
        let unchanged = match self.state.try_borrow_mut() {
            Ok(mut st) => match st.last_view.as_mut() {
                Some(view) => {
                    let same = view.save_sensitive == sensitive;
                    view.save_sensitive = sensitive;
                    same
                }
                None => false,
            },
            Err(_) => false,
        };
        if !unchanged {
            self.save_btn.set_sensitive(sensitive);
        }
    }

    /// A background write failed. The note is unsaved again, and the whole page
    /// set has to be rewritten because the canvas has already forgotten which
    /// pages it handed over.
    fn on_save_error(self: &Rc<Self>, note_id: &str, error: &str) {
        {
            let mut st = self.state.borrow_mut();
            st.pending.insert(note_id.to_string());
            st.needs_full_save.insert(note_id.to_string());
        }
        self.refresh_save_state();
        self.toast(error);
        // Try again once the burst that hit the error has died down.
        self.schedule_autosave();
    }

    fn save_now(self: &Rc<Self>) {
        if !self.has_pending_changes() {
            self.toast("保存する変更はありません");
            return;
        }
        if self.flush_saves() {
            self.toast("保存しました");
        }
    }

    /// Hand the notes with pending changes to the save worker. Returns true when
    /// everything was queued; nothing is written on this thread.
    fn flush_saves(&self) -> bool {
        let pending: Vec<String> = {
            let mut st = self.state.borrow_mut();
            if st.pending.is_empty() {
                return true;
            }
            st.pending.drain().collect()
        };
        let mut ok = true;
        let mut error_message = None;
        for id in pending {
            // Switching notes flushes first, so a pending note that is not open
            // has already been written.
            if self.canvas.note_id().as_deref() != Some(id.as_str()) {
                continue;
            }
            let full = self
                .state
                .try_borrow()
                .map(|st| st.needs_full_save.contains(&id))
                .unwrap_or(false);
            // Only the metadata and the changed pages are cloned here; the JSON
            // and the transaction run on the worker thread.
            let saved = self.canvas.save_note(|note, pages| {
                let pages: Vec<usize> = if full {
                    (0..note.pages.len()).collect()
                } else {
                    pages.to_vec()
                };
                self.save_worker.submit_note(note, &pages)
            });
            match saved {
                Some(Ok(())) => {
                    if full {
                        self.state.borrow_mut().needs_full_save.remove(&id);
                    }
                    self.canvas.with_note(|note| self.update_row(note));
                }
                Some(Err(error)) => {
                    ok = false;
                    error_message = Some(error);
                    self.state.borrow_mut().pending.insert(id);
                }
                None => {}
            }
        }
        if let Some(error) = error_message {
            self.toast(&error);
        }
        self.refresh_save_state();
        ok
    }

    /// Queue the pending writes and wait until they are all on disk. Used where
    /// the database is read straight afterwards, and on the way out.
    fn flush_saves_and_wait(&self) {
        self.flush_saves();
        // A failure is reported through the main loop, so keep it turning while
        // waiting instead of deadlocking against the callback.
        let context = glib::MainContext::default();
        while !self.save_worker.is_flushed() {
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        // Every queued generation is written, so this returns at once.
        self.save_worker.flush_and_wait();
    }

    /// Push the derived UI values into the header and the pills, skipping the
    /// widgets that already show the right value: this runs on every motion
    /// during a pan or a zoom, so most calls touch nothing at all.
    fn update_view(&self, info: ViewInfo) {
        let has_note = info.kind.is_some();
        let show_pages = has_note && info.kind != Some(NoteKind::Infinite);
        let pages = info.page_count.max(1);
        let next = LastView {
            zoom_label: format!("{:.0}%", info.zoom * 100.0),
            has_note,
            can_undo: info.can_undo,
            can_redo: info.can_redo,
            save_sensitive: has_note && self.has_pending_changes(),
            show_pages,
            page_label: format!("{} / {}", info.page.min(pages - 1) + 1, pages),
            add_page_visible: info.kind == Some(NoteKind::Paged),
        };
        // A failed borrow leaves the cache untouched, which only costs a few
        // redundant widget calls on the next update.
        let last = self
            .state
            .try_borrow_mut()
            .ok()
            .and_then(|mut st| st.last_view.replace(next.clone()));

        if last.as_ref().map(|view| view.zoom_label.as_str())
            != Some(next.zoom_label.as_str())
        {
            self.zoom_label.set_label(&next.zoom_label);
        }
        if last.as_ref().map(|view| view.has_note) != Some(next.has_note) {
            self.toolbar.root.set_visible(next.has_note);
            self.zoom_pill.set_visible(next.has_note);
        }
        if last.as_ref().map(|view| view.can_undo) != Some(next.can_undo) {
            self.undo_btn.set_sensitive(next.can_undo);
        }
        if last.as_ref().map(|view| view.can_redo) != Some(next.can_redo) {
            self.redo_btn.set_sensitive(next.can_redo);
        }
        if last.as_ref().map(|view| view.save_sensitive) != Some(next.save_sensitive) {
            self.save_btn.set_sensitive(next.save_sensitive);
        }
        if last.as_ref().map(|view| view.show_pages) != Some(next.show_pages) {
            self.page_pill.set_visible(next.show_pages);
        }
        if last.as_ref().map(|view| view.page_label.as_str())
            != Some(next.page_label.as_str())
        {
            self.page_label.set_label(&next.page_label);
        }
        if last.as_ref().map(|view| view.add_page_visible) != Some(next.add_page_visible) {
            self.add_page_btn.set_visible(next.add_page_visible);
        }

        // Selecting strokes changes which palette swatches are marked.
        if self.state.borrow().active_tool == Tool::Select {
            let (pen_color, highlight_color) = {
                let st = self.state.borrow();
                (st.pen_color.clone(), st.highlight_color.clone())
            };
            self.update_palette_ring(Tool::Select, &pen_color, &highlight_color);
        }
    }

    fn update_header(&self, note: &Note) {
        let title = if note.title.trim().is_empty() {
            "無題のノート"
        } else {
            note.title.as_str()
        };
        let mut subtitle = match note.kind {
            NoteKind::Infinite => "無限キャンバス".to_string(),
            NoteKind::Paged => format!("ページノート · {}ページ", note.pages.len()),
            NoteKind::Pdf => format!("PDF · {}ページ", note.pages.len()),
        };
        if self.has_pending_changes() {
            subtitle.push_str(" · 未保存");
        }
        self.window_title.set_title(title);
        self.window_title.set_subtitle(&subtitle);
        self.window.set_title(Some(&format!("{title} — Sumi")));
    }

    fn update_row(&self, note: &Note) {
        let meta = note.meta();
        {
            let mut st = self.state.borrow_mut();
            if let Some(existing) = st.metas.iter_mut().find(|m| m.id == meta.id) {
                *existing = meta.clone();
            }
            // The sidebar shows the most recently written note first, so a note
            // that was just touched climbs to the top of the list.
            st.metas
                .sort_by_key(|meta| std::cmp::Reverse(meta.updated_at));
            if let Some(row) = st.rows.get(&meta.id) {
                let title = if meta.title.trim().is_empty() {
                    "無題のノート".to_string()
                } else {
                    meta.title.clone()
                };
                row.title.set_text(&title);
                row.subtitle.set_text(&subtitle_text(&meta));
            }
        }
    }

    /// Apply the persisted global tool widths to the canvas at startup.
    fn restore_tool_settings(self: &Rc<Self>) {
        let settings = self.state.borrow().tool_settings();
        self.canvas.set_pen_size(settings.pen_size);
        self.canvas.set_highlighter_size(settings.highlighter_size);
        self.canvas.set_eraser_size(settings.eraser_size);
        self.canvas.set_touch_pan(settings.touch_pan);
        self.activate_tool(settings.tool);
        self.canvas.set_shape_kind(settings.shape_kind);
        self.canvas.set_shape_filled(settings.shape_filled);
        self.canvas
            .set_eraser_marker_only(settings.eraser_marker_only);
        self.toolbar.shape_fill.set_active(settings.shape_filled);
        self.update_tool_ui();
    }

    /// Write the current tool widths so the next note, page and launch reuse them.
    /// Paint the preset swatches with the colours they hold, and ring the one
    /// that matches the pen in use.
    fn refresh_presets(&self) {
        let (presets, pen_color) = {
            let st = self.state.borrow();
            (st.presets.clone(), st.pen_color.clone())
        };
        for (index, preset) in self.toolbar.presets.iter().enumerate() {
            let Some(slot) = presets.get(index) else {
                continue;
            };
            preset.provider.load_from_data(&format!(
                "button.{} {{ background-color: {}; }}",
                preset.class, slot.color
            ));
            preset.button.set_tooltip_text(Some(&format!(
                "プリセット {} · {} / {:.1}（右クリックで現在の色と太さを保存）",
                index + 1,
                slot.color,
                slot.width
            )));
            if slot.color == pen_color {
                preset.button.add_css_class("selected");
            } else {
                preset.button.remove_css_class("selected");
            }
        }
        // The custom swatch shows the colour in use when it is not from the
        // fixed palettes.
        let (highlight_color, highlighter) = {
            let st = self.state.borrow();
            (
                st.highlight_color.clone(),
                st.active_tool == Tool::Highlighter,
            )
        };
        let current = if highlighter {
            &highlight_color
        } else {
            &pen_color
        };
        let from_palette = if highlighter {
            HIGHLIGHT_COLORS.iter().any(|(_, color)| color == current)
        } else {
            PEN_COLORS.iter().any(|(_, color)| color == current)
        };
        if from_palette || !is_hex_color(current) {
            self.toolbar
                .custom_provider
                .load_from_data("button.sumi-custom-color { background-color: transparent; }");
        } else {
            self.toolbar.custom_provider.load_from_data(&format!(
                "button.sumi-custom-color {{ background-color: {current}; }}"
            ));
        }
    }

    /// Use a preset: its colour and width become the pen, and the pen becomes
    /// the active tool.
    fn apply_preset(self: &Rc<Self>, index: usize) {
        let Some(preset) = self.state.borrow().presets.get(index).cloned() else {
            return;
        };
        {
            let mut st = self.state.borrow_mut();
            st.pen_color = preset.color.clone();
            st.pen_size = preset.width;
        }
        self.canvas.set_pen_size(preset.width);
        self.canvas.set_color(&preset.color);
        self.apply_tool(Tool::Pen);
        self.update_tool_ui();
        self.refresh_presets();
        self.persist_tool_settings();
        self.canvas.area.grab_focus();
    }

    /// Store the pen in use into a preset slot.
    fn store_preset(self: &Rc<Self>, index: usize) {
        let (color, width) = {
            let st = self.state.borrow();
            (st.pen_color.clone(), st.pen_size)
        };
        {
            let mut st = self.state.borrow_mut();
            let Some(slot) = st.presets.get_mut(index) else {
                return;
            };
            slot.color = color.clone();
            slot.width = width;
        }
        self.refresh_presets();
        self.persist_tool_settings();
        self.toast(&format!(
            "プリセット {} に {color} / {width:.1} を保存しました",
            index + 1
        ));
    }

    /// Pick a colour the fixed palettes do not offer.
    fn choose_custom_color(self: &Rc<Self>) {
        let (highlighter, current) = {
            let st = self.state.borrow();
            let highlighter = st.active_tool == Tool::Highlighter;
            let current = if highlighter {
                st.highlight_color.clone()
            } else {
                st.pen_color.clone()
            };
            (highlighter, current)
        };
        let initial =
            gdk::RGBA::parse(&current).unwrap_or_else(|_| gdk::RGBA::new(0.0, 0.0, 0.0, 1.0));
        let dialog = gtk::ColorDialog::builder()
            .title("色を選択")
            .modal(true)
            .with_alpha(false)
            .build();
        let weak = Rc::downgrade(self);
        let window = self.window.clone();
        dialog.choose_rgba(
            Some(&window),
            Some(&initial),
            None::<&gio::Cancellable>,
            move |result| {
                let Ok(rgba) = result else {
                    return;
                };
                let Some(app) = weak.upgrade() else {
                    return;
                };
                let to_byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                let hex = format!(
                    "#{:02x}{:02x}{:02x}",
                    to_byte(rgba.red()),
                    to_byte(rgba.green()),
                    to_byte(rgba.blue())
                );
                app.choose_color(&hex, highlighter);
                app.canvas.area.grab_focus();
            },
        );
    }

    fn persist_tool_settings(&self) {
        let settings = self.state.borrow().tool_settings();
        if let Err(error) = self.store.borrow().save_tool_settings(&settings) {
            eprintln!("[sumi:settings] {error}");
        }
    }

    fn apply_tool(&self, tool: Tool) {
        {
            let mut st = self.state.borrow_mut();
            st.active_tool = tool;
            if tool != Tool::Eraser {
                st.last_non_eraser = tool;
            }
        }
        self.canvas.set_tool(tool);
        let color = {
            let st = self.state.borrow();
            match tool {
                Tool::Highlighter => st.highlight_color.clone(),
                _ => st.pen_color.clone(),
            }
        };
        self.canvas.set_color(&color);
        self.update_tool_ui();
        self.persist_tool_settings();
    }

    fn activate_tool(self: &Rc<Self>, tool: Tool) {
        let button = self.toolbar.button(tool).clone();
        if button.is_active() {
            self.apply_tool(tool);
        } else {
            button.set_active(true);
        }
    }

    fn choose_color(&self, color: &str, highlighter: bool) {
        let active = self.state.borrow().active_tool;
        {
            let mut st = self.state.borrow_mut();
            if highlighter {
                st.highlight_color = color.to_string();
            } else {
                st.pen_color = color.to_string();
            }
        }
        // The shape tool draws with the pen colour, so it follows the palette
        // too; the eraser and hand have no colour of their own.
        if palette_applies_to(active, highlighter) {
            self.canvas.set_color(color);
        }
        if active == Tool::Select && self.canvas.recolor_selection(color, highlighter) {
            self.canvas.area.grab_focus();
        }
        self.update_tool_ui();
        self.refresh_presets();
        self.persist_tool_settings();
    }

    fn update_tool_ui(&self) {
        let (tool, pen_color, highlight_color, pen_size, highlighter_size, eraser_size) = {
            let st = self.state.borrow();
            (
                st.active_tool,
                st.pen_color.clone(),
                st.highlight_color.clone(),
                st.pen_size,
                st.highlighter_size,
                st.eraser_size,
            )
        };
        // With the select tool the palettes recolor the selection instead.
        let show_palette = matches!(
            tool,
            Tool::Pen | Tool::Highlighter | Tool::Select | Tool::Shape
        );
        self.toolbar.palette.set_visible(show_palette);
        self.toolbar.shape_picker.set_visible(tool == Tool::Shape);
        {
            let shape_kind = self.state.borrow().shape_kind;
            for (button, kind) in &self.toolbar.shape_buttons {
                if button.is_active() != (*kind == shape_kind) {
                    button.set_active(*kind == shape_kind);
                }
            }
        }
        self.toolbar
            .pen_palette
            .set_visible(matches!(tool, Tool::Pen | Tool::Select | Tool::Shape));
        self.toolbar
            .highlight_palette
            .set_visible(matches!(tool, Tool::Highlighter | Tool::Select));
        let show_size = matches!(
            tool,
            Tool::Pen | Tool::Highlighter | Tool::Eraser | Tool::Shape
        );
        self.toolbar.size.set_visible(show_size);
        self.toolbar.size_value.set_visible(show_size);

        let (lower, upper, value) = match tool {
            Tool::Pen | Tool::Shape => (PEN_SIZE_RANGE.0, PEN_SIZE_RANGE.1, pen_size),
            Tool::Highlighter => (
                HIGHLIGHTER_SIZE_RANGE.0,
                HIGHLIGHTER_SIZE_RANGE.1,
                highlighter_size,
            ),
            Tool::Eraser => (ERASER_SIZE_RANGE.0, ERASER_SIZE_RANGE.1, eraser_size),
            Tool::Select | Tool::Hand => (PEN_SIZE_RANGE.0, PEN_SIZE_RANGE.1, pen_size),
        };
        {
            let mut st = self.state.borrow_mut();
            st.adjusting = true;
        }
        let adjustment = self.toolbar.size.adjustment();
        adjustment.set_lower(lower);
        adjustment.set_upper(upper);
        self.toolbar.size.set_value(value);
        self.toolbar.size_value.set_text(&format!("{value:.1}"));
        self.state.borrow_mut().adjusting = false;

        self.update_palette_ring(tool, &pen_color, &highlight_color);
        self.refresh_presets();
    }

    /// Marks the palette swatch that matches the current colour. With the
    /// select tool the palettes recolor the selection instead of a current
    /// colour, so there the ring follows the colours the selection uses.
    fn update_palette_ring(&self, tool: Tool, pen_color: &str, highlight_color: &str) {
        for (button, color, highlighter) in &self.toolbar.swatches {
            let visible = match tool {
                Tool::Highlighter => *highlighter,
                Tool::Pen | Tool::Shape => !*highlighter,
                Tool::Select => true,
                Tool::Eraser | Tool::Hand => false,
            };
            let is_selected = visible
                && match tool {
                    Tool::Select => self.canvas.selection_has_color(color, *highlighter),
                    _ if *highlighter => color == highlight_color,
                    _ => color == pen_color,
                };
            if is_selected {
                button.add_css_class("selected");
            } else {
                button.remove_css_class("selected");
            }
        }
    }

    /// Ask for a new title for one note, whether or not it is on screen.
    fn rename_note(self: &Rc<Self>, id: &str) {
        let open = self.canvas.note_id().as_deref() == Some(id);
        let loaded = if open {
            None
        } else {
            match self.store.borrow().load(id) {
                Ok(note) => Some(note),
                Err(error) => {
                    self.toast(&error);
                    return;
                }
            }
        };
        let current = match &loaded {
            Some(note) => note.title.clone(),
            None => self
                .canvas
                .note()
                .map(|note| note.title)
                .unwrap_or_default(),
        };
        let loaded = RefCell::new(loaded);

        let dialog = adw::AlertDialog::new(Some("名前を変更"), None);
        let entry = gtk::Entry::new();
        entry.set_text(&current);
        entry.set_activates_default(true);
        entry.set_margin_top(4);
        entry.set_margin_bottom(4);
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", "キャンセル");
        dialog.add_response("ok", "保存");
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);

        let entry_focus = entry.clone();
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_dialog: &adw::AlertDialog, response: &str| {
            if response != "ok" {
                return;
            }
            let Some(app) = weak.upgrade() else { return };
            let text = entry.text().to_string();
            let title = if text.trim().is_empty() {
                "無題のノート".to_string()
            } else {
                text.trim().to_string()
            };
            match loaded.borrow_mut().take() {
                // A closed note is retitled on disk; the open one is retitled
                // through the canvas so unsaved strokes are not thrown away.
                Some(mut note) => {
                    note.title = title;
                    note.updated_at = now_secs();
                    if let Err(error) = app.store.borrow().save_all(&note) {
                        app.toast(&error);
                        return;
                    }
                    let meta = note.meta();
                    {
                        let mut st = app.state.borrow_mut();
                        if let Some(existing) = st.metas.iter_mut().find(|m| m.id == meta.id) {
                            *existing = meta;
                        }
                        st.metas
                            .sort_by_key(|meta| std::cmp::Reverse(meta.updated_at));
                    }
                    app.refresh_list();
                }
                None => {
                    app.canvas.set_title(&title);
                    app.canvas.with_note(|note| app.update_row(note));
                    app.mark_dirty();
                }
            }
            app.canvas.area.grab_focus();
        });
        dialog.present(Some(&self.window));
        glib::idle_add_local_once(move || {
            entry_focus.grab_focus();
            entry_focus.select_region(0, -1);
        });
    }

    /// Copy a note with its pages, and its PDF background when it has one.
    fn duplicate_note(self: &Rc<Self>, id: &str) {
        self.flush_saves_and_wait();
        let source = match self.store.borrow().load(id) {
            Ok(note) => note,
            Err(error) => {
                self.toast(&error);
                return;
            }
        };
        let title = if source.title.trim().is_empty() {
            "無題のノートのコピー".to_string()
        } else {
            format!("{} のコピー", source.title.trim())
        };
        let mut copy = Note::new(source.kind, title);
        copy.page_sizes = source.page_sizes.clone();
        copy.pages = source.pages.clone();
        if let Some(name) = source.pdf_file.clone() {
            let path = self.store.borrow().pdf_path(&name);
            match self.store.borrow().import_pdf(&copy.id, &path) {
                Ok(name) => copy.pdf_file = Some(name),
                Err(error) => {
                    self.toast(&error);
                    return;
                }
            }
        }
        if let Err(error) = self.store.borrow().save_all(&copy) {
            self.toast(&error);
            return;
        }
        self.state.borrow_mut().metas.insert(0, copy.meta());
        self.state.borrow_mut().active_id = Some(copy.id.clone());
        self.open_note(copy);
        self.toast("ノートを複製しました");
    }

    /// Drop a note from the sidebar at once and delete its file a few seconds
    /// later, so the toast that follows can still put it back.
    fn delete_note(self: &Rc<Self>, id: &str) {
        if self.canvas.note_id().as_deref() == Some(id) {
            self.flush_saves_and_wait();
            self.remember_view();
            self.canvas.set_note(None, None);
        }
        let title = {
            let st = self.state.borrow();
            st.metas
                .iter()
                .find(|m| m.id == id)
                .map(|m| m.title.clone())
                .unwrap_or_default()
        };
        {
            let mut st = self.state.borrow_mut();
            st.pending.remove(id);
            st.metas.retain(|m| m.id != id);
            if st.active_id.as_deref() == Some(id) {
                st.active_id = None;
                st.active_kind = None;
            }
        }
        self.trash.borrow_mut().push(id.to_string());
        self.refresh_list();

        if self.canvas.note_id().is_none() {
            let next = self.state.borrow().metas.first().map(|m| m.id.clone());
            match next {
                Some(next) => self.select_note(&next),
                None => self.show_empty(),
            }
        }

        let label = if title.trim().is_empty() {
            "無題のノート".to_string()
        } else {
            title
        };
        let toast = adw::Toast::new(&format!("「{label}」を削除しました"));
        toast.set_button_label(Some("元に戻す"));
        toast.set_timeout(6);
        {
            let weak = Rc::downgrade(self);
            let id = id.to_string();
            toast.connect_button_clicked(move |_| {
                if let Some(app) = weak.upgrade() {
                    app.restore_note(&id);
                }
            });
        }
        self.toast.add_toast(toast);

        let weak = Rc::downgrade(self);
        let id = id.to_string();
        glib::timeout_add_seconds_local_once(7, move || {
            if let Some(app) = weak.upgrade() {
                app.purge_trash(&id);
            }
        });
    }

    /// Undo a delete: the file never left the disk, so the list is enough.
    fn restore_note(self: &Rc<Self>, id: &str) {
        let restored = {
            let mut trash = self.trash.borrow_mut();
            match trash.iter().position(|held| held == id) {
                Some(index) => {
                    trash.remove(index);
                    true
                }
                None => false,
            }
        };
        if !restored {
            return;
        }
        match self.store.borrow().list() {
            Ok(metas) => {
                self.state.borrow_mut().metas = metas;
                self.refresh_list();
                self.select_note(id);
                self.toast("元に戻しました");
            }
            Err(error) => self.toast(&error),
        }
    }

    /// The grace period is over: take the note out of the store for good.
    fn purge_trash(self: &Rc<Self>, id: &str) {
        {
            let mut trash = self.trash.borrow_mut();
            match trash.iter().position(|held| held == id) {
                Some(index) => {
                    trash.remove(index);
                }
                None => return,
            }
        }
        if let Err(error) = self.store.borrow().delete(id) {
            self.toast(&error);
            return;
        }
        let _ = self.store.borrow().delete_view(id);
    }

    /// The actions for one sidebar row, opened where it was right-clicked.
    fn show_note_menu(self: &Rc<Self>, id: &str, row: &gtk::ListBoxRow, x: f64, y: f64) {
        let popover = gtk::Popover::new();
        popover.set_parent(row);
        popover.set_has_arrow(false);
        popover.connect_closed(|popover| popover.unparent());
        let at = gdk::Rectangle::new(x as i32, y as i32, 1, 1);
        popover.set_pointing_to(Some(&at));

        let body = gtk::Box::new(Orientation::Vertical, 2);
        body.add_css_class("sumi-menu");
        body.set_width_request(190);

        let rename = menu_button("document-edit-symbolic", "名前を変更", "");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            let id = id.to_string();
            rename.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.rename_note(&id);
                }
            });
        }
        body.append(&rename);

        let duplicate = menu_button("edit-copy-symbolic", "複製", "");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            let id = id.to_string();
            duplicate.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.duplicate_note(&id);
                }
            });
        }
        body.append(&duplicate);

        let export = menu_button("document-save-as-symbolic", "PDFに書き出す", "");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            let id = id.to_string();
            export.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.export_note(&id);
                }
            });
        }
        body.append(&export);

        body.append(&gtk::Separator::new(Orientation::Horizontal));

        let delete = menu_button("edit-delete-symbolic", "削除", "");
        delete.add_css_class("destructive-action");
        {
            let weak = Rc::downgrade(self);
            let pop = popover.downgrade();
            let id = id.to_string();
            delete.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() {
                    pop.popdown();
                }
                if let Some(app) = weak.upgrade() {
                    app.delete_note(&id);
                }
            });
        }
        body.append(&delete);

        popover.set_child(Some(&body));
        popover.popup();
    }

    fn toast(&self, message: &str) {
        let toast = adw::Toast::new(message);
        toast.set_timeout(3);
        self.toast.add_toast(toast);
    }
}

fn build_note_row(meta: &NoteMeta) -> (gtk::ListBoxRow, gtk::Label, gtk::Label) {
    // CenterBox keeps the glyph in the middle of the tile on both axes; a plain
    // Box leaves the non-expanding image at the top of the 36x36 tile.
    let icon_box = gtk::CenterBox::new();
    icon_box.set_size_request(36, 36);
    icon_box.set_halign(gtk::Align::Center);
    icon_box.set_valign(gtk::Align::Center);
    icon_box.add_css_class("note-icon");
    let icon = gtk::Image::from_icon_name(meta.kind.icon());
    icon.set_pixel_size(18);
    icon_box.set_center_widget(Some(&icon));

    let title = gtk::Label::new(Some(if meta.title.trim().is_empty() {
        "無題のノート"
    } else {
        &meta.title
    }));
    title.set_xalign(0.0);
    title.set_ellipsize(pango::EllipsizeMode::End);
    title.set_width_chars(1);
    title.set_hexpand(true);
    title.add_css_class("note-title");

    let subtitle = gtk::Label::new(Some(&subtitle_text(meta)));
    subtitle.set_xalign(0.0);
    subtitle.set_ellipsize(pango::EllipsizeMode::End);
    subtitle.set_width_chars(1);
    subtitle.set_hexpand(true);
    subtitle.add_css_class("note-subtitle");

    let text = gtk::Box::new(Orientation::Vertical, 1);
    text.set_valign(gtk::Align::Center);
    text.set_hexpand(true);
    text.append(&title);
    text.append(&subtitle);

    let body = gtk::Box::new(Orientation::Horizontal, 10);
    body.set_margin_top(6);
    body.set_margin_bottom(6);
    body.set_margin_start(8);
    body.set_margin_end(8);
    body.append(&icon_box);
    body.append(&text);

    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&body));
    row.add_css_class("note-row");
    (row, title, subtitle)
}

fn subtitle_text(meta: &NoteMeta) -> String {
    let scope = match meta.kind {
        NoteKind::Infinite => "無限".to_string(),
        NoteKind::Paged => format!("{}ページ", meta.page_count),
        NoteKind::Pdf => format!("PDF · {}ページ", meta.page_count),
    };
    format!("{scope} · {}", relative_time(meta.updated_at))
}

fn relative_time(timestamp: i64) -> String {
    let diff = now_secs().saturating_sub(timestamp);
    if diff < 60 {
        "たった今".to_string()
    } else if diff < 3600 {
        format!("{}分前", diff / 60)
    } else if diff < 86_400 {
        format!("{}時間前", diff / 3600)
    } else if diff < 172_800 {
        "昨日".to_string()
    } else {
        glib::DateTime::from_unix_local(timestamp)
            .ok()
            .and_then(|dt| dt.format("%Y/%m/%d").ok())
            .map(|s| s.to_string())
            .unwrap_or_default()
    }
}

/// Turn a note title into something safe to use as a file name.
fn safe_file_stem(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\n' | '\r' | '\t' => '-',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        return "sumi".into();
    }
    trimmed.chars().take(80).collect()
}

/// A small choice button in the page menu, marked when it is the current one.
fn chip(label: &str, active: bool) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.add_css_class("flat");
    button.add_css_class("sumi-chip");
    if active {
        button.add_css_class("active");
    }
    button
}

/// A titled row of chips, with the buttons appended by the caller.
fn chip_row(title: &str) -> gtk::Box {
    let row = gtk::Box::new(Orientation::Horizontal, 4);
    row.set_margin_start(10);
    row.set_margin_end(10);
    row.set_margin_top(2);
    row.set_margin_bottom(2);
    let label = gtk::Label::new(Some(title));
    label.add_css_class("menu-item-subtitle");
    label.set_margin_end(4);
    row.append(&label);
    row
}

/// A menu row whose subtitle states the current setting.
fn menu_toggle(icon: &str, label: &str, state: &str) -> (gtk::Button, gtk::Label) {
    let button = gtk::Button::new();
    button.add_css_class("menu-item");
    button.set_halign(gtk::Align::Fill);

    let body = gtk::Box::new(Orientation::Horizontal, 10);
    let image = gtk::Image::from_icon_name(icon);
    image.set_pixel_size(17);
    body.append(&image);
    let text = gtk::Box::new(Orientation::Vertical, 0);
    let title = gtk::Label::new(Some(label));
    title.set_xalign(0.0);
    title.add_css_class("menu-item-title");
    text.append(&title);
    let state = gtk::Label::new(Some(state));
    state.set_xalign(0.0);
    state.add_css_class("menu-item-subtitle");
    text.append(&state);
    body.append(&text);
    button.set_child(Some(&body));
    (button, state)
}

fn menu_button(icon: &str, label: &str, subtitle: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("menu-item");
    button.set_halign(gtk::Align::Fill);

    let body = gtk::Box::new(Orientation::Horizontal, 10);
    let image = gtk::Image::from_icon_name(icon);
    image.set_pixel_size(17);
    body.append(&image);
    let text = gtk::Box::new(Orientation::Vertical, 0);
    let title = gtk::Label::new(Some(label));
    title.set_xalign(0.0);
    title.add_css_class("menu-item-title");
    text.append(&title);
    if !subtitle.is_empty() {
        let sub = gtk::Label::new(Some(subtitle));
        sub.set_xalign(0.0);
        sub.add_css_class("menu-item-subtitle");
        text.append(&sub);
    }
    body.append(&text);
    button.set_child(Some(&body));
    button
}

/// Whether the eraser takes everything or only highlighter marks.
fn eraser_mode_state(marker_only: bool) -> &'static str {
    if marker_only {
        "マーカーだけ消す"
    } else {
        "すべて消す"
    }
}

/// How a touch pointer behaves: scroll the note, or draw with the finger.
fn touch_pan_state(on: bool) -> &'static str {
    if on {
        "スクロール（ペンで描く）"
    } else {
        "指で描く"
    }
}

fn text_focus(window: &impl IsA<gtk::Window>) -> bool {
    let window: &gtk::Window = window.upcast_ref();
    let mut widget = gtk::prelude::GtkWindowExt::focus(window);
    while let Some(current) = widget {
        if current.is::<gtk::Entry>() || current.is::<gtk::Text>() {
            return true;
        }
        widget = current.parent();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_colour_reaches_the_tools_that_draw() {
        // Pen and shape share the pen colour; the highlighter keeps its own.
        assert!(palette_applies_to(Tool::Pen, false));
        assert!(palette_applies_to(Tool::Shape, false));
        assert!(!palette_applies_to(Tool::Pen, true));
        assert!(!palette_applies_to(Tool::Shape, true));
        assert!(palette_applies_to(Tool::Highlighter, true));
        assert!(!palette_applies_to(Tool::Highlighter, false));
        // Nothing draws with a palette colour here.
        assert!(!palette_applies_to(Tool::Eraser, false));
        assert!(!palette_applies_to(Tool::Hand, false));
        assert!(!palette_applies_to(Tool::Select, false));
        assert!(!palette_applies_to(Tool::Select, true));
    }
}
