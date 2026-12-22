use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use anyhow::Context as _;
use gpui::{
    actions, div, fill, point, prelude::*, px, relative, rgb, rgba, size, App, Bounds,
    ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, Focusable, FontWeight, GlobalElementId, KeyBinding, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, Render,
    Role, ScrollHandle, ShapedLine, SharedString, Style, TextRun, TitlebarOptions, Toggled,
    UTF16Selection, UnderlineStyle, Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;

use crate::windows_client_report::ReporterConfig;
use crate::windows_local_boot::{BootAdapter, LocalBootRequest};

const DEFAULT_CONFIG: &str = r"C:\ProgramData\Diskless Manager\client-report.json";
const DEFAULT_DRIVER_ROOT: &str = r"C:\ProgramData\Diskless Manager\Drivers";

// Dark palette approximating the operator window's previous egui appearance.
const WINDOW_BG: u32 = 0x1b1b1b;
const FIELD_BG: u32 = 0x252525;
const BORDER: u32 = 0x3c3c3c;
const TEXT: u32 = 0xdcdcdc;
const MUTED: u32 = 0x9a9a9a;
const DISABLED_TEXT: u32 = 0x6a6a6a;
const BUTTON_BG: u32 = 0x333333;
const BUTTON_BORDER: u32 = 0x454545;
const BUTTON_HOVER: u32 = 0x414141;
const SEPARATOR: u32 = 0x333333;
const ACCENT: u32 = 0x4f8cff;
const OK: u32 = 0x6fbf73;
const WARN: u32 = 0xe0b050;
const SIDEBAR_BG: u32 = 0x161616;
const SELECTED_BG: u32 = 0x2f3a4a;

const WINDOW_WIDTH: f32 = 940.;
const WINDOW_HEIGHT: f32 = 680.;

/// The pages of the sidebar, in order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Settings,
    Drivers,
    Boot,
    Service,
    About,
}

impl Page {
    const ALL: [Self; 5] = [
        Self::Settings,
        Self::Drivers,
        Self::Boot,
        Self::Service,
        Self::About,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::Drivers => "Drivers and reports",
            Self::Boot => "Diskless boot",
            Self::Service => "Service",
            Self::About => "About",
        }
    }
}

/// The preferred size, reduced to fit `visible`: the screen without the
/// taskbar. The size excludes the window frame, so `FRAME` leaves room for the
/// title bar above it. The page scrolls when it is shortened.
fn fitted_bounds(visible: Bounds<Pixels>) -> Bounds<Pixels> {
    const FRAME: f32 = 64.;
    let fitted = size(
        px(WINDOW_WIDTH).min(visible.size.width - px(FRAME)),
        px(WINDOW_HEIGHT).min(visible.size.height - px(FRAME)),
    );
    Bounds::centered_at(visible.center(), fitted)
}

fn window_bounds(cx: &App) -> WindowBounds {
    match cx.primary_display() {
        Some(display) => WindowBounds::Windowed(fitted_bounds(display.visible_bounds())),
        None => WindowBounds::centered(None, size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT)), cx),
    }
}

/// The window's shortcuts. `KeyBinding::new` panics on a name it cannot parse;
/// that includes `secondary-`, which only `KeyBinding::load` resolves.
fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("backspace", Backspace, None),
        KeyBinding::new("delete", Delete, None),
        KeyBinding::new("left", Left, None),
        KeyBinding::new("right", Right, None),
        KeyBinding::new("shift-left", SelectLeft, None),
        KeyBinding::new("shift-right", SelectRight, None),
        KeyBinding::new("tab", FocusNext, None),
        KeyBinding::new("shift-tab", FocusPrevious, None),
        KeyBinding::new("home", Home, None),
        KeyBinding::new("end", End, None),
        KeyBinding::new("ctrl-a", SelectAll, None),
        KeyBinding::new("ctrl-v", Paste, None),
        KeyBinding::new("ctrl-c", Copy, None),
        KeyBinding::new("ctrl-x", Cut, None),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, None),
    ]
}

pub fn run() -> anyhow::Result<()> {
    application().run(|cx: &mut App| {
        cx.bind_keys(key_bindings());
        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(window_bounds(cx)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Diskless Manager Windows Client".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(640.), px(480.))),
                ..Default::default()
            },
            |window, cx| {
                let view = cx.new(WorkerApp::loaded);
                view.update(cx, |app, cx| app.start_polling(cx));
                // Tab actions dispatch from the focused element, so start with one.
                let first_field = view.read(cx).server_url.focus_handle(cx);
                window.focus(&first_field, cx);
                let weak = view.downgrade();
                window.on_window_should_close(cx, move |_window, cx| {
                    weak.read_with(cx, |app, _| !app.busy).unwrap_or(true)
                });
                view
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}

actions!(
    text_input,
    [
        FocusNext,
        FocusPrevious,
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        ShowCharacterPalette,
        Paste,
        Cut,
        Copy,
    ]
);

/// Single-line text field implemented directly on gpui's input handler. gpui
/// 0.3 ships no text input widget, so this mirrors the framework's input
/// example while keeping the helper dependency-free.
struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    /// Accessible name announced for this field.
    aria_label: SharedString,
    /// Restored when an edit would leave the field empty, matching the
    /// previous per-frame default restoration for path fields.
    fallback: Option<SharedString>,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
}

impl TextInput {
    fn new(
        content: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        aria_label: impl Into<SharedString>,
        fallback: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: content.into(),
            placeholder: placeholder.into(),
            aria_label: aria_label.into(),
            fallback,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
        }
    }

    fn text(&self) -> String {
        self.content.to_string()
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx);
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                window.play_system_bell();
                return;
            }
            self.select_to(prev, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                window.play_system_bell();
                return;
            }
            self.select_to(next, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        window.request_virtual_keyboard();

        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), window, cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace(['\n', '\r'], " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }

        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        line.closest_index_for_x(position.x - bounds.left())
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;

        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }

        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;

        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }

        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        let mut boundary = 0;
        for (index, _) in self.content.char_indices() {
            if index >= offset {
                break;
            }
            boundary = index;
        }
        boundary
    }

    fn next_boundary(&self, offset: usize) -> usize {
        for (index, _) in self.content.char_indices() {
            if index > offset {
                return index;
            }
        }
        self.content.len()
    }

    /// Restores the configured default after an edit empties a path field.
    fn restore_fallback(&mut self) {
        if self.content.is_empty() {
            if let Some(fallback) = self.fallback.clone() {
                self.content = fallback;
                self.selected_range = self.content.len()..self.content.len();
                self.selection_reversed = false;
                self.marked_range = None;
            }
        }
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        self.restore_fallback();
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        if new_text.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(range.start..range.start + new_text.len());
        }
        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_length_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(insertion_start_utf16 + selected.start.min(inserted_length_utf16)
                        ..insertion_start_utf16 + selected.end.min(inserted_length_utf16)),
                )
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        self.restore_fallback();

        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        if last_layout.text != self.content {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start),
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&point)?;
        let last_layout = self.last_layout.as_ref()?;

        if last_layout.text != self.content {
            return None;
        }
        let utf8_index = last_layout.closest_index_for_x(line_point.x);
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
    /// Snapshot used for the accessibility node; the element paints from the
    /// live entity so it never renders stale text.
    value: SharedString,
    label: SharedString,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name("text-input".into()))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<gpui::accesskit::Role> {
        Some(Role::TextInput)
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        node.set_label(self.label.to_string());
        node.set_value(self.value.to_string());
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), rgba(0x9a9a9a80).into())
        } else {
            (content, style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input
            .marked_range
            .as_ref()
            .filter(|range| range.end <= display_text.len())
        {
            vec![
                TextRun {
                    len: marked_range.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked_range.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let cursor_pos = line.x_for_index(cursor);
        let (selection, cursor) = if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_pos, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    rgb(TEXT),
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(
                            bounds.left() + line.x_for_index(selected_range.start),
                            bounds.top(),
                        ),
                        point(
                            bounds.left() + line.x_for_index(selected_range.end),
                            bounds.bottom(),
                        ),
                    ),
                    rgba(0x3366ff66),
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let Some(line) = prepaint.line.take() else {
            return;
        };
        let _ = line.paint(
            bounds.origin,
            window.line_height(),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        );

        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .w_full()
            .h_full()
            .key_context("TextInput")
            .track_focus(&self.focus_handle)
            .tab_stop(true)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::show_character_palette))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .child(TextElement {
                input: cx.entity(),
                value: self.content.clone(),
                label: self.aria_label.clone(),
            })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[derive(Debug)]
enum Operation {
    ListBootNics,
    PrepareBoot(LocalBootRequest),
    Report,
    CollectNic,
    InstallNicDrivers,
    ExportAllDrivers,
    TestConnection,
    Restart,
    RestartElevated,
    Capabilities,
    ServiceRefresh,
    ServiceInstall,
    ServiceStart,
    ServiceStop,
    ServiceRestart,
}

/// What a finished background operation reports to the UI.
#[derive(Debug, Clone)]
struct OperationOutcome {
    message: String,
    /// A freshly installed driver needs a reboot before it takes effect.
    reboot_required: bool,
    adapters: Option<Vec<BootAdapter>>,
    /// Fresh service state queried from the service control manager, when the
    /// operation touched the persistent agent service.
    service_status: Option<crate::service_config::AgentServiceStatus>,
}

/// SHA-256 of the running executable, so an operator can compare it with the
/// checksum published on the GitHub release. Fails soft: an unreadable
/// executable shows as unavailable instead of blocking the GUI.
fn executable_checksum() -> Option<String> {
    use sha2::{Digest, Sha256};
    let exe = std::env::current_exe().ok()?;
    let mut file = std::fs::File::open(exe).ok()?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(format!("{:x}", hasher.finalize()))
}

impl OperationOutcome {
    fn info(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reboot_required: false,
            adapters: None,
            service_status: None,
        }
    }
}

struct WorkerApp {
    page: Page,
    service_status: Option<crate::service_config::AgentServiceStatus>,
    adapters: Vec<BootAdapter>,
    selected_adapter: String,
    confirm_preparation: bool,
    boot_nic_open: bool,
    server_url: Entity<TextInput>,
    client_id: Entity<TextInput>,
    config_path: Entity<TextInput>,
    driver_root: Entity<TextInput>,
    image_revision: Entity<TextInput>,
    export_package: bool,
    installation_verification: bool,
    elevated: bool,
    reboot_required: bool,
    build_date: String,
    checksum: Option<String>,
    status: String,
    busy: bool,
    result_receiver: Option<Receiver<OperationOutcome>>,
    page_scroll: ScrollHandle,
    status_scroll: ScrollHandle,
}

impl WorkerApp {
    /// Start from the on-disk reporter configuration so the saved server URL,
    /// toggles and test claim survive restarts. A missing or invalid file
    /// leaves the defaults untouched; the first real operation surfaces any
    /// error through the normal reporting path.
    fn loaded(cx: &mut Context<Self>) -> Self {
        let config_path = DEFAULT_CONFIG.to_string();
        let config = ReporterConfig::load(Path::new(&config_path)).ok();
        let (server_url, client_id, export_package, image_revision, installation_verification) =
            match &config {
                Some(config) => (
                    config.server_url.clone(),
                    config.client_id.clone().unwrap_or_default(),
                    config.export_package,
                    config.image_revision.clone().unwrap_or_default(),
                    config.installation_verification,
                ),
                None => (String::new(), String::new(), false, String::new(), false),
            };
        let status = if config.is_some() {
            format!("Loaded configuration from {config_path}")
        } else {
            String::new()
        };
        Self {
            page: Page::Settings,
            service_status: None,
            adapters: Vec::new(),
            selected_adapter: String::new(),
            confirm_preparation: false,
            boot_nic_open: false,
            server_url: cx.new(|cx| TextInput::new(server_url, "", "Server URL", None, cx)),
            client_id: cx.new(|cx| TextInput::new(client_id, "", "Client ID", None, cx)),
            config_path: cx.new(|cx| {
                TextInput::new(
                    config_path,
                    "",
                    "Report config",
                    Some(DEFAULT_CONFIG.into()),
                    cx,
                )
            }),
            driver_root: cx.new(|cx| {
                TextInput::new(
                    DEFAULT_DRIVER_ROOT,
                    "",
                    "Driver directory",
                    Some(DEFAULT_DRIVER_ROOT.into()),
                    cx,
                )
            }),
            image_revision: cx.new(|cx| {
                TextInput::new(image_revision, "", "Image revision (test claim)", None, cx)
            }),
            export_package,
            installation_verification,
            elevated: crate::is_elevated(),
            reboot_required: false,
            build_date: crate::build_date(),
            checksum: executable_checksum(),
            status,
            busy: false,
            result_receiver: None,
            page_scroll: ScrollHandle::new(),
            status_scroll: ScrollHandle::new(),
        }
    }

    /// Poll the worker channel on the foreground executor. The background
    /// thread stays free of UI state; only this loop touches the entities.
    fn start_polling(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            if this.update(cx, |app, cx| app.poll(cx)).is_err() {
                break;
            }
        })
        .detach();
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let outcome = self
            .result_receiver
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok());
        let Some(outcome) = outcome else {
            return;
        };
        if let Some(adapters) = outcome.adapters {
            self.adapters = adapters;
            self.selected_adapter.clear();
            self.confirm_preparation = false;
            self.boot_nic_open = false;
        }
        if let Some(status) = outcome.service_status {
            self.service_status = Some(status);
        }
        self.set_status(outcome.message);
        self.busy = false;
        // Never withdraw a pending-reboot hint on its own: a later operation
        // that reports none still leaves the drivers waiting.
        self.reboot_required |= outcome.reboot_required;
        self.result_receiver = None;
        cx.notify();
    }

    fn set_status(&mut self, status: String) {
        self.status = status;
        self.status_scroll.scroll_to_bottom();
    }

    fn input_text(input: &Entity<TextInput>, cx: &Context<Self>) -> String {
        input.read(cx).text()
    }

    fn config_path_text(&self, cx: &Context<Self>) -> String {
        let value = Self::input_text(&self.config_path, cx);
        if value.is_empty() {
            DEFAULT_CONFIG.to_string()
        } else {
            value
        }
    }

    fn driver_root_text(&self, cx: &Context<Self>) -> String {
        let value = Self::input_text(&self.driver_root, cx);
        if value.is_empty() {
            DEFAULT_DRIVER_ROOT.to_string()
        } else {
            value
        }
    }

    fn save_config(&mut self, cx: &mut Context<Self>) {
        let config_path = PathBuf::from(self.config_path_text(cx));
        let server_url = Self::input_text(&self.server_url, cx);
        let client_id = Self::input_text(&self.client_id, cx).trim().to_string();
        let image_revision = Self::input_text(&self.image_revision, cx)
            .trim()
            .to_string();
        // Save the complete ReporterConfig contract so toggles the user enabled
        // are never dropped by a hand-built JSON subset.
        let config = ReporterConfig {
            server_url: server_url.trim_end_matches('/').to_string(),
            client_id: (!client_id.is_empty()).then_some(client_id),
            export_package: self.export_package,
            image_revision: (!image_revision.is_empty()).then_some(image_revision),
            installation_verification: self.installation_verification,
        };
        let result = (|| -> anyhow::Result<()> {
            if let Some(parent) = config_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)?;
            Ok(())
        })();
        let status = match result {
            Ok(()) => format!("Saved client configuration to {}", config_path.display()),
            Err(error) => format!("Failed to save configuration: {error:#}"),
        };
        self.set_status(status);
        cx.notify();
    }

    fn start(&mut self, operation: Operation, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if matches!(
            operation,
            Operation::Report | Operation::CollectNic | Operation::TestConnection
        ) && Self::input_text(&self.server_url, cx).trim().is_empty()
        {
            self.set_status("Enter a server URL before running this operation.".to_string());
            cx.notify();
            return;
        }
        if matches!(
            operation,
            Operation::Report | Operation::CollectNic | Operation::TestConnection
        ) {
            self.save_config(cx);
            if self.status.starts_with("Failed to save") {
                return;
            }
        }
        if matches!(operation, Operation::RestartElevated) && self.elevated {
            self.set_status("This application is already elevated.".to_string());
            cx.notify();
            return;
        }

        let config_path = PathBuf::from(self.config_path_text(cx));
        let driver_root = PathBuf::from(self.driver_root_text(cx));
        let (sender, receiver) = mpsc::channel::<OperationOutcome>();
        self.result_receiver = Some(receiver);
        self.busy = true;
        self.set_status("Running operation...".to_string());
        thread::spawn(move || {
            let outcome = run_operation(operation, &config_path, &driver_root);
            let _ = sender.send(outcome);
        });
        cx.notify();
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            self.boot_nic_open = false;
            self.page_scroll.set_offset(point(px(0.), px(0.)));
            // The Install button depends on whether the service exists.
            if page == Page::Service && self.service_status.is_none() {
                self.start(Operation::ServiceRefresh, cx);
            }
            cx.notify();
        }
    }

    /// Page list, with the states that matter on every page below it.
    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.page;
        let pages = Page::ALL.into_iter().enumerate().map(|(index, page)| {
            let selected = page == current;
            div()
                .id(ElementId::named_usize("page", index))
                .flex()
                .items_center()
                .h(px(32.))
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(rgb(if selected { SELECTED_BG } else { SIDEBAR_BG }))
                .text_sm()
                .text_color(rgb(if selected { TEXT } else { MUTED }))
                .role(Role::Tab)
                .aria_label(page.title())
                .aria_selected(selected)
                .focusable()
                .tab_stop(true)
                .focus_visible(|style| style.border_color(rgb(ACCENT)))
                .cursor_pointer()
                .when(selected, |this| this.bg(rgb(SELECTED_BG)))
                .when(!selected, |this| {
                    this.hover(|style| style.bg(rgb(BUTTON_BG)))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.show_page(page, cx)))
                .child(page.title())
        });
        let pages = div()
            .id("pages")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .gap_1()
            .role(Role::TabList)
            .aria_label("Pages")
            .children(pages);

        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(190.))
            .h_full()
            .p_3()
            .gap_3()
            .bg(rgb(SIDEBAR_BG))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Diskless Manager"),
            )
            .child(pages)
            .child(action_button(
                "open-command-prompt",
                "Open Command Prompt",
                true,
                |_, _, _| crate::command_prompt::open(std::ptr::null_mut()),
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(if self.elevated { OK } else { WARN }))
                    .child(if self.elevated {
                        "Running elevated."
                    } else {
                        "Not running elevated; driver installation needs elevation."
                    }),
            )
            .when(!self.elevated, |this| {
                this.child(action_button(
                    "restart-elevated",
                    "Restart elevated",
                    !self.busy,
                    cx.listener(|this, _, _, cx| this.start(Operation::RestartElevated, cx)),
                ))
            })
            .when(self.reboot_required, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(rgb(WARN))
                        .child("Windows must restart to finish the changes."),
                )
                .child(action_button(
                    "restart-now",
                    "Restart now",
                    !self.busy,
                    cx.listener(|this, _, _, cx| this.start(Operation::Restart, cx)),
                ))
            })
    }

    fn render_about(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_sm().child(
                "Install signed NIC drivers, then prepare this Windows installation for diskless iSCSI boot.",
            ))
            .child(small_text(format!(
                "Version {} · built {} UTC",
                crate::HELPER_VERSION,
                self.build_date
            )))
            .child(small_text(match &self.checksum {
                Some(checksum) => format!("SHA-256: {checksum}"),
                None => "SHA-256: unavailable".to_string(),
            }))
            .child(div().flex().child(action_button(
                "capabilities",
                "Capabilities",
                !self.busy,
                cx.listener(|this, _, _, cx| this.start(Operation::Capabilities, cx)),
            )))
            .child(small_text(
                "The command-line protocol remains available for server-side SSH servicing. Run this executable with no arguments to open this window.",
            ))
    }

    fn render_settings(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(setting_row(
                "Server URL",
                field("server-url", &self.server_url),
            ))
            .child(setting_row(
                "Client ID",
                field("client-id", &self.client_id),
            ))
            .child(setting_row(
                "Report config",
                field("report-config", &self.config_path),
            ))
            .child(setting_row(
                "Export driver packages",
                checkbox(
                    "export-driver-packages",
                    self.export_package,
                    true,
                    "Export driver packages",
                    "",
                    cx.listener(|this, _, _, cx| {
                        this.export_package = !this.export_package;
                        cx.notify();
                    }),
                ),
            ))
            .child(setting_row(
                "Installation verification",
                checkbox(
                    "installation-verification",
                    self.installation_verification,
                    true,
                    "Shut down when verified",
                    "Shut down when verified",
                    cx.listener(|this, _, _, cx| {
                        this.installation_verification = !this.installation_verification;
                        cx.notify();
                    }),
                ),
            ))
            .child(setting_row(
                "Image revision (test claim)",
                field("image-revision", &self.image_revision),
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(action_button(
                        "save-configuration",
                        "Save configuration",
                        true,
                        cx.listener(|this, _, _, cx| this.save_config(cx)),
                    ))
                    .child(action_button(
                        "test-server-connection",
                        "Test server connection",
                        !self.busy,
                        cx.listener(|this, _, _, cx| this.start(Operation::TestConnection, cx)),
                    )),
            )
    }

    fn render_client_operations(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy;
        let elevated = self.elevated;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(setting_row(
                "Driver directory",
                field("driver-directory", &self.driver_root),
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(action_button(
                        "report-client",
                        "Report client",
                        !busy,
                        cx.listener(|this, _, _, cx| this.start(Operation::Report, cx)),
                    ))
                    .child(action_button(
                        "collect-nics",
                        "Collect and upload NICs",
                        !busy,
                        cx.listener(|this, _, _, cx| this.start(Operation::CollectNic, cx)),
                    ))
                    .child(action_button(
                        "install-nic-drivers",
                        "Install local NIC drivers",
                        !busy && elevated,
                        cx.listener(|this, _, _, cx| this.start(Operation::InstallNicDrivers, cx)),
                    ))
                    .child(action_button(
                        "export-driver-packages",
                        "Export all driver packages",
                        !busy && elevated,
                        cx.listener(|this, _, _, cx| this.start(Operation::ExportAllDrivers, cx)),
                    )),
            )
    }

    fn render_boot_preparation(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy;
        let selected = !self.selected_adapter.is_empty() && self.elevated && !self.reboot_required;
        let selected_name = self
            .adapters
            .iter()
            .find(|nic| nic.id == self.selected_adapter)
            .map(|nic| format!("{} — {}", nic.name, nic.mac))
            .unwrap_or_else(|| "Select the boot NIC".to_string());
        let adapters = self.adapters.clone();
        let selected_adapter = self.selected_adapter.clone();
        let dropdown_open = self.boot_nic_open;

        let combo = div()
            .id("boot-nic-combo")
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .h(px(26.))
            .px_2()
            .rounded_sm()
            .border_1()
            .border_color(rgb(BORDER))
            .bg(rgb(FIELD_BG))
            .text_sm()
            .text_color(rgb(if busy { DISABLED_TEXT } else { TEXT }))
            .role(Role::ComboBox)
            .aria_label("Boot NIC")
            .aria_expanded(dropdown_open)
            .focusable()
            .tab_stop(!busy)
            .focus_visible(|style| style.border_color(rgb(ACCENT)))
            .when(!busy, |this| {
                this.cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.boot_nic_open = !this.boot_nic_open;
                        cx.notify();
                    }))
            })
            .child(div().child(selected_name))
            .child(div().text_xs().child(if dropdown_open { "▲" } else { "▼" }));

        let adapter_options = dropdown_open.then(|| {
            div()
                .flex()
                .flex_col()
                .mt_1()
                .border_1()
                .border_color(rgb(BORDER))
                .rounded_sm()
                .overflow_hidden()
                .when(adapters.is_empty(), |this| {
                    this.child(
                        div()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .child("No adapters found. Refresh boot adapters."),
                    )
                })
                .children(adapters.into_iter().enumerate().map(|(index, adapter)| {
                    let adapter_id = adapter.id.clone();
                    let is_selected = adapter.id == selected_adapter;
                    let label = format!(
                        "{} | {} | {} | {}",
                        adapter.name, adapter.description, adapter.mac, adapter.status
                    );
                    div()
                        .id(ElementId::named_usize("boot-nic-option", index))
                        .px_2()
                        .py_1()
                        .text_sm()
                        .when(is_selected, |this| this.bg(rgb(SELECTED_BG)))
                        .when(!busy, |this| {
                            this.cursor_pointer()
                                .hover(|style| style.bg(rgb(BUTTON_HOVER)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.selected_adapter = adapter_id.clone();
                                    this.confirm_preparation = false;
                                    this.boot_nic_open = false;
                                    cx.notify();
                                }))
                        })
                        .child(label)
                }))
        });

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_sm().child(
                "Use a reference Windows 10/11 installation with the intended Ethernet NIC installed. This action changes this PC's boot settings.",
            ))
            .child(action_button(
                "refresh-boot-adapters",
                "Refresh boot adapters",
                !busy,
                cx.listener(|this, _, _, cx| this.start(Operation::ListBootNics, cx)),
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().text_color(rgb(MUTED)).child("Boot NIC"))
                    .child(combo)
                    .children(adapter_options),
            )
            .child(checkbox(
                "confirm-boot-change",
                self.confirm_preparation,
                !busy,
                "I want to change this Windows installation's boot settings.",
                "I want to change this Windows installation's boot settings.",
                cx.listener(|this, _, _, cx| {
                    this.confirm_preparation = !this.confirm_preparation;
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(action_button(
                        "preview-preparation",
                        "Preview preparation",
                        !busy && selected,
                        cx.listener(|this, _, _, cx| {
                            let adapter_id = this.selected_adapter.clone();
                            this.start(
                                Operation::PrepareBoot(LocalBootRequest {
                                    adapter_id,
                                    apply: false,
                                }),
                                cx,
                            );
                        }),
                    ))
                    .child(action_button(
                        "prepare-boot",
                        "Prepare for diskless boot",
                        !busy && selected && self.confirm_preparation,
                        cx.listener(|this, _, _, cx| {
                            let adapter_id = this.selected_adapter.clone();
                            this.start(
                                Operation::PrepareBoot(LocalBootRequest {
                                    adapter_id,
                                    apply: true,
                                }),
                                cx,
                            );
                            this.confirm_preparation = false;
                            cx.notify();
                        }),
                    )),
            )
            .child(small_text(
                "Install NIC drivers first. Preparation saves original registry values and requires a restart. Capture/import the image on the server after a full shutdown.",
            ))
    }

    fn render_service(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy;
        let installed = self
            .service_status
            .as_ref()
            .is_some_and(|status| status.installed);
        let service_state = self
            .service_status
            .as_ref()
            .map(|status| status.state.clone())
            .unwrap_or_else(|| "not queried".to_string());
        let mut details = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_sm().child(format!("State: {service_state}")));
        if let Some(status) = &self.service_status {
            details = details.child(div().text_sm().child(format!("PID: {}", status.pid)));
            if let Some(time) = &status.last_report_utc {
                details = details.child(div().text_sm().child(format!(
                    "Last report: {} ({})",
                    time,
                    status
                        .last_report_ok
                        .map(|ok| if ok { "ok" } else { "failed" })
                        .unwrap_or("unknown")
                )));
            }
            if let Some(error) = &status.last_error {
                details = details.child(div().text_sm().child(format!("Last error: {error}")));
            }
            if let Some(next) = &status.next_report_utc {
                details = details.child(div().text_sm().child(format!("Next report: {next}")));
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_sm().child(
                "The agent reports this client to the server when Windows starts and every six hours. Installing it needs administrator rights. To remove it, run diskless-windows-servicer.exe service uninstall from an elevated command line.",
            ))
            .child(details)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(action_button(
                        "refresh-service-status",
                        "Refresh service status",
                        !busy,
                        cx.listener(|this, _, _, cx| this.start(Operation::ServiceRefresh, cx)),
                    ))
                    .child(action_button(
                        "install-service",
                        "Install service",
                        !busy && self.elevated && !installed,
                        cx.listener(|this, _, _, cx| this.start(Operation::ServiceInstall, cx)),
                    ))
                    .child(action_button(
                        "start-service",
                        "Start service",
                        !busy,
                        cx.listener(|this, _, _, cx| this.start(Operation::ServiceStart, cx)),
                    ))
                    .child(action_button(
                        "stop-service",
                        "Stop service",
                        !busy,
                        cx.listener(|this, _, _, cx| this.start(Operation::ServiceStop, cx)),
                    ))
                    .child(action_button(
                        "restart-service",
                        "Restart service",
                        !busy,
                        cx.listener(|this, _, _, cx| this.start(Operation::ServiceRestart, cx)),
                    )),
            )
    }

    fn render_status(&mut self) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(separator())
            .child(div().text_sm().child("Status"))
            .child(
                div()
                    .id("status-log")
                    .max_h(px(150.))
                    .overflow_y_scroll()
                    .track_scroll(&self.status_scroll)
                    .p_2()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(BORDER))
                    .bg(rgb(FIELD_BG))
                    .font_family("Consolas")
                    .text_xs()
                    .text_color(rgb(TEXT))
                    .whitespace_normal()
                    .child(self.status.clone()),
            )
            .when(self.busy, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().h(px(4.)).flex_1().rounded_full().bg(rgb(ACCENT)))
                        .child(div().text_xs().text_color(rgb(MUTED)).child("Working...")),
                )
            })
    }
}

impl Render for WorkerApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sidebar = self.render_sidebar(cx);
        let page = match self.page {
            Page::Settings => self.render_settings(cx).into_any_element(),
            Page::Drivers => self.render_client_operations(cx).into_any_element(),
            Page::Boot => self.render_boot_preparation(cx).into_any_element(),
            Page::Service => self.render_service(cx).into_any_element(),
            Page::About => self.render_about(cx).into_any_element(),
        };
        // Outside the scrolled page: every operation reports here.
        let status = self.render_status();

        div()
            .flex()
            .size_full()
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
            .bg(rgb(WINDOW_BG))
            .text_color(rgb(TEXT))
            .child(sidebar)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .child(
                        div()
                            .id("client-page")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .track_scroll(&self.page_scroll)
                            .p_4()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(section_heading(self.page.title()))
                            .child(page),
                    )
                    .child(div().flex_shrink_0().px_4().pb_3().child(status)),
            )
    }
}

fn separator() -> impl IntoElement {
    div().h(px(1.)).w_full().flex_shrink_0().bg(rgb(SEPARATOR))
}

fn small_text(text: impl Into<SharedString>) -> impl IntoElement {
    div().text_xs().text_color(rgb(MUTED)).child(text.into())
}

fn section_heading(label: &'static str) -> impl IntoElement {
    div()
        .text_lg()
        .font_weight(FontWeight::SEMIBOLD)
        .child(label)
}

fn setting_row(label: &'static str, control: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .w(px(210.))
                .flex_shrink_0()
                .text_sm()
                .text_color(rgb(MUTED))
                .child(label),
        )
        .child(div().flex_1().min_w(px(0.)).child(control))
}

fn field(id: &'static str, input: &Entity<TextInput>) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .w_full()
        .h(px(26.))
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(FIELD_BG))
        .overflow_hidden()
        .text_sm()
        .text_color(rgb(TEXT))
        .line_height(px(18.))
        .child(input.clone())
}

fn action_button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(28.))
        .px_3()
        .rounded_sm()
        .border_1()
        .border_color(rgb(if enabled { BUTTON_BORDER } else { 0x2f2f2f }))
        .bg(rgb(if enabled { BUTTON_BG } else { 0x262626 }))
        .text_sm()
        .text_color(rgb(if enabled { TEXT } else { DISABLED_TEXT }))
        .role(Role::Button)
        .aria_label(label)
        // A disabled control keeps its focus: Tab does nothing in a window
        // without a focused element, and every operation disables its button.
        .focusable()
        .tab_stop(enabled)
        .focus_visible(|style| style.border_color(rgb(ACCENT)))
        .when(enabled, |this| {
            this.cursor_pointer()
                .hover(|style| style.bg(rgb(BUTTON_HOVER)))
                .on_click(on_click)
        })
        .child(label)
}

fn checkbox(
    id: &'static str,
    checked: bool,
    enabled: bool,
    aria_label: &'static str,
    visible_label: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .role(Role::CheckBox)
        .aria_label(aria_label)
        .aria_toggled(if checked {
            Toggled::True
        } else {
            Toggled::False
        })
        .text_sm()
        .text_color(rgb(if enabled { TEXT } else { DISABLED_TEXT }))
        .focusable()
        .tab_stop(enabled)
        .focus_visible(|style| style.text_color(rgb(ACCENT)))
        .when(enabled, |this| this.cursor_pointer().on_click(on_click))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(14.))
                .flex_shrink_0()
                .rounded_sm()
                .border_1()
                .border_color(rgb(BORDER))
                .bg(rgb(if checked { ACCENT } else { FIELD_BG }))
                .text_size(px(10.))
                .text_color(rgb(0xffffff))
                .when(checked, |this| this.child("✓")),
        )
        .when(!visible_label.is_empty(), |this| this.child(visible_label))
}

/// Register the agent service through the console program beside this window.
/// It hosts the service, so this executable must not register itself.
fn install_service(report_config: &Path) -> anyhow::Result<String> {
    let program = std::env::current_exe()
        .context("failed to resolve this executable")?
        .with_file_name("diskless-windows-servicer.exe");
    anyhow::ensure!(
        program.is_file(),
        "{} is missing; keep it beside this program to install the service",
        program.display()
    );
    let program = program
        .to_str()
        .context("the program path is not valid Unicode")?;
    let report_config = report_config
        .to_str()
        .context("the report config path is not valid Unicode")?;
    crate::windows_client_report::run_bounded(
        program,
        &["service", "install", "--report-config", report_config],
    )?;
    Ok("Installed the DisklessManagerAgent service. It starts with Windows; use Start service to start it now.".to_string())
}

fn run_operation(operation: Operation, config_path: &Path, driver_root: &Path) -> OperationOutcome {
    let result: anyhow::Result<OperationOutcome> = match operation {
        Operation::ListBootNics => crate::windows_local_boot::list_adapters().map(|adapters| OperationOutcome {
            message: format!("Found {} wired PCI adapter(s). Select the NIC used for LAN boot.", adapters.len()),
            reboot_required: false,
            adapters: Some(adapters),
            service_status: None,
        }),
        Operation::PrepareBoot(ref request) => crate::windows_local_boot::prepare(request).map(|result| {
            let mut message = if result.applied {
                format!("Windows boot preparation completed for {}.\nRegistry backup: {}\nRestart from the local disk, then shut down fully and capture/import the image on the server. Configure the client for PXE/iPXE iSCSI boot.\n", result.adapter.name, result.backup_path.as_deref().unwrap_or_default())
            } else { format!("Preview for {} (no changes applied):\n", result.adapter.name) };
            for change in &result.plan.changes {
                message.push_str(&format!("{}\\{} = {:?}\n", change.key, change.name, change.value));
            }
            for warning in &result.plan.warnings { message.push_str(&format!("\n{warning}")); }
            OperationOutcome {
                message,
                reboot_required: result.reboot_required,
                adapters: None,
                service_status: None,
            }
        }),
        Operation::Report => crate::windows_client_report::run_report_client(config_path)
            .map(|()| OperationOutcome::info("Client report uploaded successfully.")),
        Operation::CollectNic => crate::windows_client_report::run_collect_nic(config_path)
            .map(|()| OperationOutcome::info("NIC packages collected and uploaded successfully.")),
        Operation::InstallNicDrivers => {
            crate::windows_client_report::install_nic_drivers(driver_root).map(|summary| {
                let mut message = format!(
                    "Processed {} INF package(s): {} installed, {} had no matching device.",
                    summary.inf_count,
                    summary.installed_count(),
                    summary.no_matching_device_count()
                );
                if summary.reboot_required() {
                    message.push_str(" Restart the client to start using the new drivers.");
                }
                let per_package = summary
                    .packages
                    .iter()
                    .map(|package| format!("{} — {}", package.inf, package.outcome))
                    .collect::<Vec<_>>()
                    .join("\n");
                OperationOutcome {
                    message: format!("{message}\n{per_package}"),
                    reboot_required: summary.reboot_required(),
                    adapters: None,
                    service_status: None,
                }
            })
        }
        Operation::ExportAllDrivers => {
            crate::windows_client_report::collect_all_drivers(driver_root).map(|count| {
                OperationOutcome::info(format!(
                    "Exported {count} third-party driver package(s) to {}.",
                    driver_root.display()
                ))
            })
        }
        Operation::TestConnection => {
            crate::windows_client_report::test_server_connection(config_path)
                .map(|()| OperationOutcome::info("Server connection test succeeded."))
        }
        Operation::Restart => crate::windows_client_report::restart_client()
            .map(|()| OperationOutcome::info("Restarting the client in 5 seconds...")),
        Operation::RestartElevated => crate::windows_client_report::restart_elevated().map(|()| {
            OperationOutcome::info("Relaunching this application with administrator rights...")
        }),
        Operation::Capabilities => Ok(OperationOutcome::info(
            serde_json::to_string_pretty(&crate::capabilities())
                .unwrap_or_else(|_| "{}".to_string()),
        )),
        Operation::ServiceRefresh => {
            let path = std::path::Path::new(crate::service_config::DEFAULT_SERVICE_CONFIG);
            crate::windows_agent_service::status(path).map(|status| OperationOutcome {
                message: format!("Service state: {}", status.state),
                reboot_required: false,
                adapters: None,
                service_status: Some(status),
            })
        }
        Operation::ServiceInstall => (|| {
            let message = install_service(config_path)?;
            let path = std::path::Path::new(crate::service_config::DEFAULT_SERVICE_CONFIG);
            let status = crate::windows_agent_service::status(path)?;
            Ok(OperationOutcome {
                message,
                reboot_required: false,
                adapters: None,
                service_status: Some(status),
            })
        })(),
        Operation::ServiceStart => (|| {
            crate::windows_agent_service::start()?;
            let path = std::path::Path::new(crate::service_config::DEFAULT_SERVICE_CONFIG);
            let status = crate::windows_agent_service::status(path)?;
            Ok(OperationOutcome {
                message: "The DisklessManagerAgent service is running.".to_string(),
                reboot_required: false,
                adapters: None,
                service_status: Some(status),
            })
        })(),
        Operation::ServiceStop => (|| {
            crate::windows_agent_service::stop()?;
            let path = std::path::Path::new(crate::service_config::DEFAULT_SERVICE_CONFIG);
            let status = crate::windows_agent_service::status(path)?;
            Ok(OperationOutcome {
                message: "The DisklessManagerAgent service is stopped.".to_string(),
                reboot_required: false,
                adapters: None,
                service_status: Some(status),
            })
        })(),
        Operation::ServiceRestart => (|| {
            crate::windows_agent_service::restart()?;
            let path = std::path::Path::new(crate::service_config::DEFAULT_SERVICE_CONFIG);
            let status = crate::windows_agent_service::status(path)?;
            Ok(OperationOutcome {
                message: "The DisklessManagerAgent service restarted.".to_string(),
                reboot_required: false,
                adapters: None,
                service_status: Some(status),
            })
        })(),
    };
    match result {
        Ok(outcome) => outcome,
        Err(error) => {
            let mut message = format!("Operation failed: {error:#}");
            // Only point at the client log when this operation writes one.
            match operation {
                Operation::Report
                | Operation::CollectNic
                | Operation::TestConnection
                | Operation::InstallNicDrivers
                | Operation::ExportAllDrivers => {
                    let base = match operation {
                        Operation::InstallNicDrivers | Operation::ExportAllDrivers => {
                            driver_root.parent().unwrap_or(driver_root)
                        }
                        _ => config_path.parent().unwrap_or_else(|| Path::new(".")),
                    };
                    message.push_str(&format!(
                        "\nDetails: {}",
                        crate::windows_client_report::log_path(base).display()
                    ));
                }
                Operation::Restart
                | Operation::RestartElevated
                | Operation::Capabilities
                | Operation::ListBootNics
                | Operation::PrepareBoot(_)
                | Operation::ServiceRefresh
                | Operation::ServiceInstall
                | Operation::ServiceStart
                | Operation::ServiceStop
                | Operation::ServiceRestart => {}
            }
            OperationOutcome::info(message)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fitted_bounds, point, px, size, Bounds, WINDOW_HEIGHT, WINDOW_WIDTH};

    #[test]
    fn the_window_and_its_title_bar_fit_a_small_screen() {
        let screen =
            |width, height| Bounds::new(point(px(0.), px(0.)), size(px(width), px(height)));
        let small = fitted_bounds(screen(1024., 560.));
        assert_eq!(small.size, size(px(WINDOW_WIDTH), px(496.)));
        assert_eq!(small.origin.y, px(32.));
        assert_eq!(
            fitted_bounds(screen(1920., 1032.)).size,
            size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT))
        );
    }

    /// An invalid shortcut once closed the window before it could open.
    #[test]
    fn every_shortcut_is_valid() {
        assert!(!super::key_bindings().is_empty());
    }
}
