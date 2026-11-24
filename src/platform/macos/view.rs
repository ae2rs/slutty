//! A window's view: input, IME and drawing for the panes of one mux window.
//!
//! The view keeps only what belongs to the window on screen; the mux, the
//! renderer and the config are the app's ([`super::state`]). A display link
//! that is paused while nothing changes paces the frames.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use libghostty_vt::color::Rgb;
use libghostty_vt::key::{self, Key, Mods};
use libghostty_vt::mouse;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSDragOperation, NSDraggingInfo, NSEvent, NSEventModifierFlags, NSPasteboardTypeFileURL, NSResponder, NSScreen,
    NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions, NSView, NSViewLayerContentsRedrawPolicy,
    NSWindowDelegate, NSWindowOcclusionState,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound, NSNotification, NSObject, NSPoint, NSRange,
    NSRangePointer, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSUInteger,
};
use objc2_metal::MTLDevice;
use objc2_quartz_core::{CADisplayLink, CALayer, CATransaction};

use super::keys;
use super::layout::Layout;
use super::quick_select::QuickSelect;
use super::state::{self, App, with_app};
use super::tab_bar::{self, Strip};
use super::ticker;
use crate::animation::Live;
use crate::client::{ModeKey, mode_key};
use crate::config::{self, Config, OptionAsAlt};
use crate::keys::Outcome;
use crate::mux::{Axis, PaneId, Rect, WindowId};
use crate::proto::Hover;
use crate::proto::{Command, Input, KeyEvent, Mode, ModeOp, MouseEvent};
use crate::renderer::{Line, Overlay, PaneDraw, RectInstance, Renderer, Shown, Surface, Tint};
use crate::status;
use crate::terminal::copy_mode;
use crate::terminal::{CellStyle, SearchStatus};

/// Output this recent makes a flood. A frame can take hundreds of
/// milliseconds when a screen is full of glyphs never drawn before, and the
/// main thread that draws also reads the output, so during a flood a frame
/// builds rows for at most [`FLOOD_BUDGET`] and leaves the rest for later.
const FLOOD_QUIET: Duration = Duration::from_millis(100);
const FLOOD_BUDGET: Duration = Duration::from_millis(4);
/// After a frame left rows unbuilt, the least time to the next, so reading
/// gets most of the main thread. Finished frames are not held back, so
/// typing stays at one refresh.
const UNFINISHED_FRAME: Duration = Duration::from_millis(33);

pub struct Ivars {
    window: WindowId,
    surface: RefCell<Surface>,
    /// Over the tab bar row: what changes there with time alone, such as rho's
    /// spinners, so it updates without drawing the window.
    strip_surface: RefCell<Surface>,
    /// What the strip shows; `None` while it is hidden.
    strip: RefCell<Option<Strip>>,
    /// Some of the window shows on a screen; see [`TerminalView::update_on_screen`].
    on_screen: Cell<bool>,
    /// The zones last reported live, so the timer is armed again only when
    /// they change.
    live: Cell<Live>,
    /// The last key press or focus, which a blinking cursor's phase starts
    /// from.
    input_at: Cell<Instant>,
    /// The active pane's cursor blinks, as last drawn.
    cursor_blinks: Cell<bool>,
    /// The blinking zones the window's surface shows.
    shown: Cell<Shown>,
    /// When the window last gained focus, which the stats' refreshes count
    /// from.
    focused_at: Cell<Instant>,
    /// The tab bar shows system stats, as last drawn.
    shows_status: Cell<bool>,
    /// The stats refresh last made, from [`crate::animation::Phase::status`].
    status_phase: Cell<u64>,
    link: OnceCell<Retained<CADisplayLink>>,
    /// When a pane in the window last showed new output.
    output_at: Cell<Option<Instant>>,
    /// When the last frame was presented, if it left rows for a later one.
    unfinished_at: Cell<Option<Instant>>,
    layout: Cell<Layout>,
    /// Each tab's cells in the tab bar, for clicks.
    tab_cells: RefCell<Vec<Range<usize>>>,
    /// The tab under the pointer.
    hover_tab: Cell<Option<usize>>,
    focused: Cell<bool>,
    /// Text the input method is composing.
    marked: RefCell<String>,
    /// Text committed while `keyDown` runs the input method; `None` outside.
    key_texts: RefCell<Option<Vec<String>>>,
    /// Focus, preedit or the tab bar changed: draw even if no pane did.
    pub(super) overlay_dirty: Cell<bool>,
    /// The cursor cell in view coordinates, for placing the IME window.
    cursor_rect: Cell<NSRect>,
    /// Fractions of a line left over from trackpad scrolling.
    scroll_remainder: Cell<f64>,
    /// The pane a mouse button went down in; drags and the release go there.
    pub(super) mouse_pane: Cell<Option<PaneId>>,
    /// The left button went down to select text, not for the program.
    pub(super) selecting: Cell<bool>,
    /// Where a selecting drag is, and whether it selects a rectangle.
    pub(super) drag: Cell<Option<([f64; 2], bool)>>,
    /// An autoscroll step is scheduled.
    pub(super) autoscrolling: Cell<bool>,
    pub(super) hover: RefCell<Option<Hover>>,
    /// The cell under the pointer last asked about for links.
    pub(super) hover_cell: Cell<Option<(PaneId, u16, u16)>>,
    pub(super) quick: RefCell<Option<QuickSelect>>,
    /// While picking a pane, each pane's label; empty otherwise.
    pane_labels: RefCell<Vec<(char, PaneId)>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    pub struct TerminalView;

    unsafe impl NSObjectProtocol for TerminalView {}

    impl TerminalView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method_id(makeBackingLayer))]
        fn make_backing_layer(&self) -> Retained<CALayer> {
            Retained::into_super(self.ivars().surface.borrow().layer().clone())
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            self.relayout();
        }

        #[unsafe(method(viewDidChangeBackingProperties))]
        fn view_did_change_backing_properties(&self) {
            let Some(window) = self.window() else { return };
            let scale = window.backingScaleFactor();
            self.ivars().surface.borrow().layer().setContentsScale(scale);
            self.ivars().strip_surface.borrow().layer().setContentsScale(scale);
            let changed = with_app(|app| {
                if app.scale == scale {
                    return false;
                }
                app.scale = scale;
                app.load_fonts();
                true
            });
            if changed == Some(true) {
                state::views().iter().for_each(|view| view.relayout());
            }
        }

        #[unsafe(method(step:))]
        fn step(&self, _link: &CADisplayLink) {
            let ivars = self.ivars();
            let now = Instant::now();
            // The link keeps running after an unfinished frame, and the next
            // waits its turn.
            if ivars.unfinished_at.get().is_some_and(|at| now.duration_since(at) < UNFINISHED_FRAME) {
                return;
            }
            // Damage unpauses the link again, and so does an unfinished frame;
            // until then nothing runs.
            if let Some(link) = ivars.link.get() {
                link.setPaused(true);
            }
            self.draw();
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            self.restart_blink();
            if !self.bind_key(event) {
                self.handle_key_down(event);
            }
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            let code = event.keyCode();
            let swallowed = with_app(|app| {
                let found = app.swallowed.iter().position(|&c| c == code);
                found.map(|i| app.swallowed.swap_remove(i)).is_some()
            });
            if swallowed == Some(false) && self.ivars().marked.borrow().is_empty() {
                self.send_key(event, key::Action::Release, None, Mods::empty());
            }
        }

        // Command and control chords reach performKeyEquivalent before
        // keyDown and the menus, and some (ctrl+tab, ctrl+esc) never reach
        // keyDown at all.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            self.key_equivalent(event)
        }

        #[unsafe(method(paste:))]
        fn paste(&self, _sender: Option<&AnyObject>) {
            self.paste_clipboard();
        }

        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            NSDragOperation::Copy
        }

        /// Dropped files go to the pane under the pointer as their paths.
        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            let point = self.convertPoint_fromView(sender.draggingLocation(), None);
            let s = self.window().map_or(1.0, |w| w.backingScaleFactor());
            let under = with_app(|app| self.pane_at(app, [point.x * s, point.y * s]).map(|(pane, ..)| pane));
            under
                .flatten()
                .or_else(|| self.active_pane())
                .is_some_and(|pane| self.paste_from(&sender.draggingPasteboard(), pane))
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.left_down(event);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.left_up(event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.left_dragged(event);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.pointer_moved(event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            self.set_hover(None);
            self.set_hover_tab(None);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.send_mouse(event, mouse::Action::Press, Some(mouse::Button::Right));
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.send_mouse(event, mouse::Action::Release, Some(mouse::Button::Right));
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.send_mouse(event, mouse::Action::Press, Some(mouse::Button::Middle));
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.send_mouse(event, mouse::Action::Release, Some(mouse::Button::Middle));
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let mods = keys::mods(event.modifierFlags());
            let dy = event.scrollingDeltaY();
            let precise = event.hasPreciseScrollingDeltas();
            let point = self.pixel_point(event);
            let remainder = &self.ivars().scroll_remainder;
            with_app(|app| {
                // Positive deltas scroll toward older output.
                let lines = if precise {
                    let cell = f64::from(app.renderer.metrics().cell_height) / app.scale;
                    let total = remainder.get() - dy / cell;
                    remainder.set(total.fract());
                    total.trunc() as isize
                } else if dy == 0.0 {
                    0
                } else {
                    -(dy.signum() as isize) * isize::try_from(app.config().mouse.wheel_lines).unwrap_or(1)
                };
                if let Some((pane, x, y)) = self.pane_at(app, point) {
                    let lines = i32::try_from(lines).unwrap_or(0);
                    app.input(Input::Scroll { pane, lines, mods, x, y });
                }
            });
            self.request_frame();
        }
    }

    unsafe impl NSTextInputClient for TerminalView {
        #[unsafe(method(insertText:replacementRange:))]
        fn insert_text(&self, string: &AnyObject, _replacement: NSRange) {
            let text = string_of(string);
            let ivars = self.ivars();
            if !ivars.marked.borrow().is_empty() {
                ivars.marked.borrow_mut().clear();
                ivars.overlay_dirty.set(true);
                self.request_frame();
            }
            let mut texts = ivars.key_texts.borrow_mut();
            if let Some(texts) = texts.as_mut() {
                texts.push(text);
            } else {
                // Committed outside a key press, such as from the emoji picker.
                drop(texts);
                self.send_text(&text);
            }
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        fn set_marked_text(&self, string: &AnyObject, _selected: NSRange, _replacement: NSRange) {
            *self.ivars().marked.borrow_mut() = string_of(string);
            self.ivars().overlay_dirty.set(true);
            self.request_frame();
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.ivars().marked.borrow_mut().clear();
            self.ivars().overlay_dirty.set(true);
            self.request_frame();
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            !self.ivars().marked.borrow().is_empty()
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            let marked = self.ivars().marked.borrow();
            if marked.is_empty() {
                NSRange::new(NSNotFound as NSUInteger, 0)
            } else {
                NSRange::new(0, marked.encode_utf16().count())
            }
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            NSRange::new(NSNotFound as NSUInteger, 0)
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        fn attributed_substring(&self, _range: NSRange, _actual: NSRangePointer) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, _point: NSPoint) -> NSUInteger {
            NSNotFound as NSUInteger
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        fn first_rect_for_character_range(&self, _range: NSRange, _actual: NSRangePointer) -> NSRect {
            let rect = self.convertRect_toView(self.ivars().cursor_rect.get(), None);
            self.window().map_or(rect, |w| w.convertRectToScreen(rect))
        }

        #[unsafe(method(doCommandBySelector:))]
        fn do_command_by_selector(&self, _selector: Sel) {
            // Keys AppKit maps to editing commands (Enter, arrows, ctrl
            // chords) are sent by keyDown; doing nothing here also avoids
            // NSResponder's beep.
        }
    }

    unsafe impl NSWindowDelegate for TerminalView {
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            self.set_focused(true);
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            self.set_focused(false);
        }

        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_did_change_occlusion_state(&self, _notification: &NSNotification) {
            self.update_on_screen();
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &NSNotification) {
            self.update_on_screen();
        }

        #[unsafe(method(windowDidChangeScreen:))]
        fn window_did_change_screen(&self, _notification: &NSNotification) {
            self.update_on_screen();
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            // The link retains the view; invalidating it breaks the cycle.
            if let Some(link) = self.ivars().link.get() {
                link.invalidate();
            }
            let window = self.ivars().window;
            with_app(|app| app.request(Command::CloseWindow { window }));
            state::remove_view(window);
        }
    }
);

impl TerminalView {
    /// A view for mux window `window`. Call [`TerminalView::start`] once it
    /// is in its NSWindow.
    pub fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        window: WindowId,
        layout: Layout,
        device: &ProtocolObject<dyn MTLDevice>,
        scale: f64,
    ) -> Retained<Self> {
        let surface = Surface::new(device, scale);
        let strip_surface = Surface::transparent(device, scale);
        strip_surface.layer().setHidden(true);
        surface.layer().addSublayer(strip_surface.layer());
        let ivars = Ivars {
            window,
            surface: RefCell::new(surface),
            strip_surface: RefCell::new(strip_surface),
            strip: RefCell::new(None),
            on_screen: Cell::new(false),
            live: Cell::new(Live::default()),
            input_at: Cell::new(Instant::now()),
            cursor_blinks: Cell::new(false),
            shown: Cell::new(Shown::ALL),
            focused_at: Cell::new(Instant::now()),
            shows_status: Cell::new(false),
            status_phase: Cell::new(0),
            link: OnceCell::new(),
            output_at: Cell::new(None),
            unfinished_at: Cell::new(None),
            layout: Cell::new(layout),
            tab_cells: RefCell::new(Vec::new()),
            hover_tab: Cell::new(None),
            focused: Cell::new(false),
            marked: RefCell::new(String::new()),
            key_texts: RefCell::new(None),
            overlay_dirty: Cell::new(true),
            cursor_rect: Cell::new(NSRect::ZERO),
            scroll_remainder: Cell::new(0.0),
            mouse_pane: Cell::new(None),
            selecting: Cell::new(false),
            drag: Cell::new(None),
            autoscrolling: Cell::new(false),
            hover: RefCell::new(None),
            hover_cell: Cell::new(None),
            quick: RefCell::new(None),
            pane_labels: RefCell::new(Vec::new()),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view.setWantsLayer(true);
        view.setLayerContentsRedrawPolicy(NSViewLayerContentsRedrawPolicy::Never);
        // SAFETY: a constant AppKit defines.
        view.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }]));
        view
    }

    pub fn mux_window(&self) -> WindowId {
        self.ivars().window
    }

    /// Starts frame pacing. Call once the view is in its window.
    pub fn start(&self) {
        // SAFETY: `step:` is defined above and takes the link.
        let link = unsafe { self.displayLinkWithTarget_selector(self, sel!(step:)) };
        // SAFETY: the main run loop and a valid mode.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        let _ = self.ivars().link.set(link);
        // Pointer motion over the view, for links and programs that track it.
        let options = NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveInKeyWindow
            | NSTrackingAreaOptions::InVisibleRect;
        // SAFETY: the view outlives its tracking area, which it owns.
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                options,
                Some(self),
                None,
            )
        };
        self.addTrackingArea(&area);
        self.relayout();
        self.tabs_changed();
        self.update_on_screen();
    }

    /// Draws on the next display refresh.
    pub fn request_frame(&self) {
        if let Some(link) = self.ivars().link.get() {
            link.setPaused(false);
        }
    }

    /// A pane in the window has new output: draw it, spaced out during a
    /// flood.
    pub fn output_arrived(&self) {
        self.ivars().output_at.set(Some(Instant::now()));
        self.request_frame();
    }

    fn flooding(&self, now: Instant) -> bool {
        self.ivars().output_at.get().is_some_and(|at| now.duration_since(at) < FLOOD_QUIET)
    }

    /// Shows the tabs and title as they are now.
    pub fn tabs_changed(&self) {
        let window = self.ivars().window;
        let title = with_app(|app| {
            let w = app.mirror.window(window)?;
            let (tabs, active) = (&w.tabs, w.active_tab);
            let title = tabs.get(active)?.info.title();
            let title = if title.is_empty() { "slutty" } else { title };
            // AeroSpace and rho find windows by this title.
            Some(if tabs.len() > 1 { format!("[{}/{}] {title}", active + 1, tabs.len()) } else { title.to_owned() })
        })
        .flatten();
        if let (Some(title), Some(window)) = (title, self.window()) {
            window.setTitle(&NSString::from_str(&title));
        }
        self.ivars().overlay_dirty.set(true);
        self.request_frame();
    }

    pub fn close_window(&self) {
        if let Some(window) = self.window() {
            window.close();
        }
    }

    /// Fits the panes to the view after a resize, scale or font change, and
    /// draws at once so the window never shows a stretched frame.
    pub fn relayout(&self) {
        let ivars = self.ivars();
        let size = self.bounds().size;
        let window = ivars.window;
        let layout = with_app(|app| {
            let m = app.renderer.metrics();
            let layout = Layout::new(size, app.scale, m, app.config().window.padding, app.tab_bar);
            app.input(Input::Resize { window, size: layout.area });
            layout
        });
        let Some(layout) = layout else { return };
        ivars.layout.set(layout);
        let size = NSSize::new(f64::from(layout.width), f64::from(layout.height));
        ivars.surface.borrow().layer().setDrawableSize(size);
        self.place_strip(layout);
        ivars.overlay_dirty.set(true);
        self.draw();
    }

    /// Lays the strip over the tab bar row, hidden until it is drawn again.
    fn place_strip(&self, layout: Layout) {
        let ivars = self.ivars();
        let surface = ivars.surface.borrow();
        let strip = ivars.strip_surface.borrow();
        let scale = surface.layer().contentsScale();
        let height = f64::from(layout.area.cell_height);
        let size = CGSize::new(f64::from(layout.width) / scale, height / scale);
        let bounds = surface.layer().bounds();
        let y = if surface.layer().isGeometryFlipped() { 0.0 } else { bounds.size.height - size.height };
        // Moved, resized and hidden at once, not animated.
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        strip.layer().setFrame(CGRect::new(CGPoint::new(0.0, y), size));
        strip.layer().setHidden(true);
        CATransaction::commit();
        strip.layer().setDrawableSize(CGSize::new(f64::from(layout.width), height));
        *ivars.strip.borrow_mut() = None;
    }

    /// Draws if a visible pane or the window's own chrome changed. Returns
    /// whether it drew.
    fn draw(&self) -> bool {
        let ivars = self.ivars();
        let window = ivars.window;
        let layout = ivars.layout.get();
        let overlay_dirty = ivars.overlay_dirty.replace(false);
        let focused = ivars.focused.get();
        let now = Instant::now();
        let flooding = self.flooding(now);
        let marked = ivars.marked.borrow();
        let drawn = with_app(|app| {
            // Whatever happens below, the server may send these panes again.
            let undrawn = app.mirror.take_undrawn(window);
            if !undrawn.is_empty() {
                app.input(Input::Drawn { panes: undrawn });
            }
            let App { mirror, renderer, settings, status, .. } = app;
            let config = &settings.config;
            let m = renderer.metrics();
            let mut chrome = Vec::new();
            let mut strip = None;
            let items = &config.tab_bar.status;
            let shows_status = layout.tab_bar && !items.is_empty() && settings.error.is_none();
            ivars.shows_status.set(shows_status);
            if layout.tab_bar {
                let cols = (layout.width / m.cell_width) as usize;
                let status_end = cols.saturating_sub(tab_bar::EDGE);
                // Tabs stop a cell short of the widest the stats can get.
                let tab_cols = if shows_status { status_end.saturating_sub(status::width(items) + 1) } else { cols };
                let tabs: Vec<_> = mirror.window(window).map_or_else(Vec::new, |w| {
                    let tabs = w.tabs.iter().enumerate();
                    tabs.map(|(i, tab)| tab_bar::TabView { active: i == w.active_tab, info: &tab.info }).collect()
                });
                let bar = tab_bar::build(
                    &tabs,
                    &config.theme,
                    tab_cols,
                    config.tab_bar.max_width,
                    layout.width as f32,
                    focused,
                    ivars.hover_tab.get(),
                );
                *ivars.tab_cells.borrow_mut() = bar.tabs;
                if (!bar.spinners.is_empty() || shows_status) && settings.error.is_none() {
                    let frame = ticker::phase(Live::default(), Instant::now()).spinner;
                    let status = if shows_status {
                        tab_bar::status(items, &status.stats(), &config.theme, focused)
                    } else {
                        Vec::new()
                    };
                    let background = bar.line.background;
                    strip = Some(Strip { spinners: bar.spinners, background, frame, status_end, status });
                }
                chrome.push(bar.line);
            }
            if let Some(err) = &settings.error {
                chrome.push(banner(err, config, layout));
            }
            let active = mirror.active_pane(window);
            let dividers = mirror.window(window).map(|w| w.dividers.clone()).unwrap_or_default();
            let floats: Vec<PaneId> =
                mirror.window(window).map(|w| w.floats.iter().map(|(id, _)| *id).collect()).unwrap_or_default();
            // Copied before the frames, which hold the mirror borrowed.
            let overlays: Vec<(PaneId, crate::proto::PaneOverlay)> = mirror
                .window(window)
                .map(|w| w.shown().filter_map(|(id, _)| Some((id, mirror.overlay(id)?.clone()))).collect())
                .unwrap_or_default();
            let visible = mirror.visible(window);
            if !overlay_dirty && !visible.iter().any(|(_, _, frame)| frame.changed) {
                return None;
            }
            let theme = &config.theme;
            let cell = |x: u16, y: u16| {
                [layout.origin[0] + u32::from(x) * m.cell_width, layout.origin[1] + u32::from(y) * m.cell_height]
                    .map(|v| v as f32)
            };
            let (cw, ch) = (m.cell_width as f32, m.cell_height as f32);
            let mut rects = Vec::new();
            let split = visible.len() > 1;
            let [r, g, b] = theme.split;
            let stroke = m.stroke.max(1) as f32;
            for (axis, rect) in &dividers {
                let [x, y] = cell(rect.x, rect.y);
                let (pos, size) = match axis {
                    // A vertical line down the middle of the gap column.
                    Axis::Row => ([x + (cw - stroke) / 2.0, y], [stroke, f32::from(rect.rows) * ch]),
                    Axis::Column => ([x, y + (ch - stroke) / 2.0], [f32::from(rect.cols) * cw, stroke]),
                };
                rects.push(RectInstance::new(pos, size, [r, g, b, 255]));
            }
            for (label, pane) in ivars.pane_labels.borrow().iter() {
                let Some((_, rect, _)) = visible.iter().find(|(id, ..)| id == pane) else { continue };
                let [x, y] = cell(rect.x + rect.cols.saturating_sub(3) / 2, rect.y + rect.rows / 2);
                let mut line = Line::new(x, y, 3.0 * cw, rgb(theme.ansi[4]));
                line.push_str(&format!(" {label} "), rgb(theme.background), BOLD);
                chrome.push(line);
            }
            // Drawn with their pane, so a float covers those of the panes below.
            let mut pane_rects: BTreeMap<PaneId, Vec<RectInstance>> = BTreeMap::new();
            let span_rect = |row: u16, start: u16, end: u16, color: [u8; 4]| {
                let size = [f32::from(end.saturating_sub(start)) * cw, ch];
                RectInstance::new([f32::from(start) * cw, f32::from(row) * ch], size, color)
            };
            let tint = |c: config::Rgb, alpha: u8| [c[0], c[1], c[2], alpha];
            for (id, overlay) in &overlays {
                let Some(&(_, rect, _)) = visible.iter().find(|(p, ..)| p == id) else { continue };
                for h in &overlay.highlights {
                    let color = if h.current { tint(theme.ansi[3], 128) } else { tint(theme.ansi[4], 80) };
                    pane_rects.entry(*id).or_default().push(span_rect(h.row, h.start, h.end, color));
                }
                if let Mode::Search(search) = &overlay.mode {
                    let [x, y] = cell(rect.x, rect.y + rect.rows.saturating_sub(1));
                    let mut line = Line::new(x, y, f32::from(rect.cols) * cw, rgb(theme.selection_bg));
                    let text: String = search_bar(search).chars().take(usize::from(rect.cols)).collect();
                    line.push_str(&text, rgb(theme.foreground), CellStyle::default());
                    chrome.push(line);
                }
            }
            if let Some(quick) = &*ivars.quick.borrow()
                && let Some(&(_, rect, _)) = visible.iter().find(|(p, ..)| *p == quick.pane)
            {
                for m in quick.shown() {
                    let span = &m.span;
                    let color = tint(theme.ansi[4], 80);
                    pane_rects.entry(quick.pane).or_default().push(span_rect(span.row, span.start, span.end, color));
                    let [x, y] = cell(rect.x + span.start, rect.y + span.row);
                    let width = m.label.chars().count() as f32 * cw;
                    let mut line = Line::new(x, y, width, rgb(theme.ansi[3]));
                    line.push_str(&m.label, rgb(theme.background), BOLD);
                    chrome.push(line);
                }
            }
            if let Some(hover) = &*ivars.hover.borrow() {
                let width = f32::from(hover.end.saturating_sub(hover.start)) * cw;
                let [r, g, b] = theme.foreground;
                let pos = [f32::from(hover.start) * cw, f32::from(hover.row) * ch + m.underline_offset as f32];
                pane_rects.entry(hover.pane).or_default().push(RectInstance::new(pos, [width, stroke], [r, g, b, 255]));
            }
            let mut cursor = None;
            let mut cursor_blinks = false;
            let deadline = flooding.then(|| now + FLOOD_BUDGET);
            let mut panes: Vec<PaneDraw<'_>> = visible
                .into_iter()
                .map(|(id, rect, frame)| {
                    let is_active = Some(id) == active;
                    let origin = cell(rect.x, rect.y);
                    if is_active && let Some(c) = frame.cursor {
                        cursor = Some([origin[0] + f32::from(c.x) * cw, origin[1] + f32::from(c.y) * ch]);
                    }
                    let preedit = if is_active { marked.as_str() } else { "" };
                    let copy_cursor = overlays.iter().find(|(p, _)| *p == id).and_then(|(_, o)| o.copy_cursor);
                    let overlay = Overlay { focused: focused && is_active, copy_cursor, preedit };
                    cursor_blinks |= is_active && overlay.cursor_blinks(frame.cursor);
                    let tint = if split && !is_active { INACTIVE } else { Tint::NONE };
                    let mut rects = pane_rects.remove(&id).unwrap_or_default();
                    let floating = floats.contains(&id);
                    if floating {
                        let [r, g, b] = if is_active { theme.ansi[4] } else { theme.split };
                        let size = [f32::from(rect.cols) * cw, f32::from(rect.rows) * ch];
                        rects.extend(outline(size, stroke, [r, g, b, 255]));
                    }
                    PaneDraw { id, frame, origin, overlay, tint, deadline, rects, floating }
                })
                .collect();
            ivars.cursor_blinks.set(cursor_blinks);
            // Whether text blinks is known only once built; with none, `text`
            // hides nothing.
            let live = Live { text: ivars.on_screen.get() && focused, ..self.live() };
            let phase = ticker::phase(live, Instant::now());
            let shown = Shown { cursor: phase.cursor, text: phase.text };
            ivars.shown.set(shown);
            let surface = &mut ivars.surface.borrow_mut();
            renderer.render(surface, &mut panes, &rects, &chrome, Some(rgb(theme.background)), shown);
            let pending = panes.iter().any(|pane| pane.frame.changed);
            self.show_strip(renderer, strip);
            Some((cursor, m, pending))
        })
        .flatten();
        self.note_live();
        let Some((cursor, m, pending)) = drawn else { return false };
        log::trace!("frame presented");
        // Rows left past a flood's deadline go in a later frame. Outside a
        // flood only a full atlas leaves rows, and retrying would never idle.
        let unfinished = pending && flooding;
        ivars.unfinished_at.set(unfinished.then_some(now));
        if unfinished {
            self.request_frame();
        }
        if let Some([x, y]) = cursor {
            let s = self.window().map_or(1.0, |w| w.backingScaleFactor());
            ivars.cursor_rect.set(NSRect::new(
                NSPoint::new(f64::from(x) / s, f64::from(y) / s),
                NSSize::new(f64::from(m.cell_width) / s, f64::from(m.cell_height) / s),
            ));
        }
        true
    }

    /// Draws `strip` on its surface if it differs from what is there, or
    /// hides the surface for `None`.
    fn show_strip(&self, renderer: &mut Renderer, strip: Option<Strip>) {
        let ivars = self.ivars();
        if *ivars.strip.borrow() == strip {
            return;
        }
        let surface = &mut ivars.strip_surface.borrow_mut();
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        surface.layer().setHidden(strip.is_none());
        CATransaction::commit();
        if let Some(strip) = &strip {
            let lines = strip.lines(renderer.metrics());
            renderer.render(surface, &mut [], &[], &lines, None, Shown::ALL);
            log::trace!("strip presented");
        }
        *ivars.strip.borrow_mut() = strip;
    }

    /// The zones animating in this window now.
    pub fn live(&self) -> Live {
        let ivars = self.ivars();
        let on_screen = ivars.on_screen.get();
        Live {
            spinner: on_screen && ivars.strip.borrow().as_ref().is_some_and(|s| !s.spinners.is_empty()),
            cursor: (on_screen && ivars.focused.get() && ivars.cursor_blinks.get()).then(|| ivars.input_at.get()),
            text: on_screen && ivars.focused.get() && ivars.surface.borrow().blinks_text(),
            status: (on_screen && ivars.focused.get() && ivars.shows_status.get()).then(|| ivars.focused_at.get()),
        }
    }

    /// Arms the timer again if the live zones changed.
    fn note_live(&self) {
        let live = self.live();
        if self.ivars().live.replace(live) != live {
            ticker::reschedule();
        }
    }

    /// Brings the live zones to what they show at `now`, drawing only those
    /// that changed.
    pub fn animate(&self, now: Instant) {
        let ivars = self.ivars();
        let live = self.live();
        let phase = ticker::phase(live, now);
        // Cloned out first: `show_strip` writes the cell.
        let current = ivars.strip.borrow().clone();
        if let Some(current) = current {
            let mut strip = current.clone();
            if live.spinner {
                strip.frame = phase.spinner;
            }
            let refresh = live.status.is_some() && ivars.status_phase.replace(phase.status) != phase.status;
            if refresh || strip != current {
                with_app(|app| {
                    if refresh {
                        app.status.refresh(now);
                        let config = &app.settings.config;
                        strip.status =
                            tab_bar::status(&config.tab_bar.status, &app.status.stats(), &config.theme, true);
                    }
                    self.show_strip(&mut app.renderer, Some(strip));
                });
            }
        }
        let shown = Shown { cursor: phase.cursor, text: phase.text };
        if shown != ivars.shown.get() {
            let redrawn = with_app(|app| app.renderer.redraw(&ivars.surface.borrow(), shown));
            if redrawn == Some(true) {
                ivars.shown.set(shown);
                log::trace!("blink presented");
            } else {
                ivars.overlay_dirty.set(true);
                self.draw();
            }
        }
    }

    /// Shows a blinking cursor and starts its phase and cut-off over.
    pub(super) fn restart_blink(&self) {
        let now = Instant::now();
        self.ivars().input_at.set(now);
        self.animate(now);
        self.note_live();
    }

    /// Reads whether the window shows on a screen: not covered, minimized or
    /// hidden, and with at least a cell of it on a display. AeroSpace parks
    /// windows of other workspaces in a screen corner, which counts as
    /// visible to macOS.
    fn update_on_screen(&self) {
        let on_screen = self.window().is_some_and(|window| {
            let visible = window.occlusionState().contains(NSWindowOcclusionState::Visible);
            let frame = window.frame();
            let area = self.ivars().layout.get().area;
            let scale = window.backingScaleFactor();
            let cell = (f64::from(area.cell_width) / scale, f64::from(area.cell_height) / scale);
            let shown = NSScreen::screens(self.mtm()).iter().any(|screen| {
                let s = screen.frame();
                let width = (frame.max().x.min(s.max().x) - frame.min().x.max(s.min().x)).max(0.0);
                let height = (frame.max().y.min(s.max().y) - frame.min().y.max(s.min().y)).max(0.0);
                width >= cell.0 && height >= cell.1
            });
            visible && shown
        });
        if self.ivars().on_screen.replace(on_screen) != on_screen {
            log::trace!("window on screen: {on_screen}");
            self.animate(Instant::now());
            self.note_live();
        }
    }

    fn set_focused(&self, focused: bool) {
        self.ivars().focused.set(focused);
        if focused {
            let now = Instant::now();
            self.ivars().input_at.set(now);
            self.ivars().focused_at.set(now);
            // The stats show fresh at once; `draw` lays them out.
            self.ivars().status_phase.set(0);
            with_app(|app| {
                if !app.settings.config.tab_bar.status.is_empty() {
                    app.status.refresh(now);
                }
            });
        }
        let window = self.ivars().window;
        with_app(|app| app.input(Input::Focus { window, focused }));
        self.ivars().overlay_dirty.set(true);
        self.request_frame();
    }

    /// A point of a mouse event in device pixels from the view's corner.
    pub(super) fn pixel_point(&self, event: &NSEvent) -> [f64; 2] {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let s = self.window().map_or(1.0, |w| w.backingScaleFactor());
        [point.x * s, point.y * s]
    }

    /// The pane under a point, or the one a mouse button went down in, with
    /// the point relative to that pane.
    pub(super) fn pane_at(&self, app: &App, [x, y]: [f64; 2]) -> Option<(PaneId, f32, f32)> {
        let ivars = self.ivars();
        let layout = ivars.layout.get();
        let m = app.renderer.metrics();
        let window = app.mirror.window(ivars.window)?;
        let corner = |rect: Rect| {
            let x = f64::from(layout.origin[0] + u32::from(rect.x) * m.cell_width);
            let y = f64::from(layout.origin[1] + u32::from(rect.y) * m.cell_height);
            (
                x,
                y,
                x + f64::from(u32::from(rect.cols) * m.cell_width),
                y + f64::from(u32::from(rect.rows) * m.cell_height),
            )
        };
        let (pane, rect) = match ivars.mouse_pane.get() {
            Some(captured) => (captured, window.rect(captured)?),
            // From the top: floats first.
            None => window.shown().rev().find(|(_, rect)| {
                let (left, top, right, bottom) = corner(*rect);
                (left..right).contains(&x) && (top..bottom).contains(&y)
            })?,
        };
        let (left, top, ..) = corner(rect);
        Some((pane, (x - left) as f32, (y - top) as f32))
    }

    /// Activates the tab under a click in the tab bar. Returns whether the
    /// click was in the tab bar.
    pub(super) fn click_tab_bar(&self, event: &NSEvent) -> bool {
        let Some(tab) = self.tab_at(self.pixel_point(event)) else { return false };
        if let Some(tab) = tab {
            let window = self.ivars().window;
            with_app(|app| app.request(Command::ActivateTab { window, index: tab }));
        }
        true
    }

    /// The tab under a point, or `None` outside the tab bar.
    pub(super) fn tab_at(&self, [x, y]: [f64; 2]) -> Option<Option<usize>> {
        let cell = self.ivars().layout.get().tab_bar_cell(x, y)?;
        Some(self.ivars().tab_cells.borrow().iter().position(|cells| cells.contains(&cell)))
    }

    pub(super) fn set_hover_tab(&self, tab: Option<usize>) {
        if self.ivars().hover_tab.replace(tab) != tab {
            self.ivars().overlay_dirty.set(true);
            self.request_frame();
        }
    }

    fn key_equivalent(&self, event: &NSEvent) -> bool {
        let focused =
            self.window().is_some_and(|w| w.firstResponder().is_some_and(|r| std::ptr::eq(&*r, self.as_ref())));
        if !focused {
            return false;
        }
        if self.bind_key(event) {
            return true;
        }
        let flags = event.modifierFlags();
        let ctrl = flags.contains(NSEventModifierFlags::Control) && !flags.contains(NSEventModifierFlags::Command);
        if ctrl {
            self.handle_key_down(event);
        }
        ctrl
    }

    /// Runs the binding or the pane mode this key press belongs to. Returns
    /// whether either used the key, which then does not reach the program.
    fn bind_key(&self, event: &NSEvent) -> bool {
        if !self.ivars().marked.borrow().is_empty() {
            return false;
        }
        if self.pick_pane(event) || self.quick_select_key(event) {
            return true;
        }
        let typed = |flags| event.charactersByApplyingModifiers(flags).and_then(|s| s.to_string().chars().next());
        let code = event.keyCode();
        let flags = event.modifierFlags();
        let Some(press) = keys::press(code, flags, typed(NSEventModifierFlags(0)), typed(NSEventModifierFlags::Shift))
        else {
            return false;
        };
        let window = self.ivars().window;
        // Copy mode and search take keys first, as WezTerm's key tables do,
        // unless a binding is half typed.
        let mode = with_app(|app| {
            if !app.matcher.is_idle() {
                return None;
            }
            let pane = app.mirror.active_pane(window)?;
            let mode = &app.mirror.overlay(pane)?.mode;
            let key = mode_key(mode, app.jump_pending == Some(pane), press);
            if let ModeKey::Op(op) = key {
                app.jump_pending = matches!(op, ModeOp::Copy(copy_mode::Command::Jump(_))).then_some(pane);
                app.input(Input::Mode { pane, op });
            }
            Some(key)
        });
        match mode.flatten() {
            Some(ModeKey::Op(_) | ModeKey::Swallow) => {
                self.swallow(code);
                return true;
            }
            Some(ModeKey::Unused) | None => {}
        }
        let outcome = with_app(|app| {
            let outcome = app.matcher.press(&app.settings.config.keys, press);
            log::trace!("{press:?}: {outcome:?}");
            outcome
        });
        let used = match outcome {
            Some(Outcome::Run(action)) => {
                self.run_action(action);
                true
            }
            Some(Outcome::Handled) => true,
            // A mode keeps the keys it does not know from the program.
            Some(Outcome::Unbound) | None => with_app(|app| {
                let pane = app.mirror.active_pane(window);
                pane.and_then(|p| app.mirror.overlay(p)).is_some_and(|o| o.mode != Mode::None)
            })
            .unwrap_or(false),
        };
        if used {
            self.swallow(code);
        }
        used
    }

    /// Keeps the release of a key a binding used from the program.
    pub(super) fn swallow(&self, code: u16) {
        with_app(|app| {
            // No key-up comes for keys pressed with command, so keep few.
            app.swallowed.retain(|&c| c != code);
            app.swallowed.push(code);
            if app.swallowed.len() > 8 {
                app.swallowed.remove(0);
            }
        });
    }

    fn option_is_alt(&self, flags: NSEventModifierFlags) -> bool {
        let setting = with_app(|app| app.config().terminal.option_as_alt).unwrap_or(OptionAsAlt::None);
        let (left, right) = keys::option_sides(flags);
        match setting {
            OptionAsAlt::None => false,
            OptionAsAlt::Left => left && !right,
            OptionAsAlt::Right => right && !left,
            OptionAsAlt::Both => left || right,
        }
    }

    fn handle_key_down(&self, event: &NSEvent) {
        let ivars = self.ivars();
        let action = if event.isARepeat() { key::Action::Repeat } else { key::Action::Press };
        let flags = event.modifierFlags();
        let composing = !ivars.marked.borrow().is_empty();

        if !composing && self.option_is_alt(flags) {
            // An Alt chord skips the input method: its text is the key
            // without Option, which the encoder prefixes with ESC.
            let without = NSEventModifierFlags(flags.0 & !NSEventModifierFlags::Option.0);
            let text = event.charactersByApplyingModifiers(without).map(|s| s.to_string());
            let text = text.filter(|t| keys::is_text(t));
            let consumed = keys::mods(flags) & Mods::SHIFT;
            self.send_key(event, action, text.as_deref(), if text.is_some() { consumed } else { Mods::empty() });
            return;
        }

        *ivars.key_texts.borrow_mut() = Some(Vec::new());
        let events = NSArray::from_slice(&[event]);
        self.interpretKeyEvents(&events);
        let texts = ivars.key_texts.borrow_mut().take().unwrap_or_default();

        if composing {
            // Text the input method commits belongs to no key.
            for text in &texts {
                self.send_text(text);
            }
        } else if !texts.is_empty() {
            // Shift and a composing Option made the text.
            let consumed = keys::mods(flags) & (Mods::SHIFT | Mods::ALT | Mods::ALT_SIDE);
            for text in texts.iter().filter(|t| keys::is_text(t)) {
                self.send_key(event, action, Some(text), consumed);
            }
            if texts.iter().any(|t| !keys::is_text(t)) {
                self.send_key(event, action, None, Mods::empty());
            }
        } else if ivars.marked.borrow().is_empty() {
            self.send_key(event, action, None, Mods::empty());
        }
        // Otherwise the input method used the key.
    }

    fn send_key(&self, event: &NSEvent, action: key::Action, text: Option<&str>, consumed: Mods) {
        let unshifted = event
            .charactersByApplyingModifiers(NSEventModifierFlags(0))
            .and_then(|s| s.to_string().chars().next())
            .filter(|c| keys::is_text(c.encode_utf8(&mut [0; 4])));
        self.send_key_event(KeyEvent {
            key: keys::key(event.keyCode()),
            action,
            mods: keys::mods(event.modifierFlags()),
            consumed,
            text: text.map(str::to_owned),
            unshifted,
        });
    }

    fn send_text(&self, text: &str) {
        self.send_key_event(KeyEvent {
            key: Key::Unidentified,
            action: key::Action::Press,
            mods: Mods::empty(),
            consumed: Mods::empty(),
            text: Some(text.to_owned()),
            unshifted: None,
        });
    }

    pub(super) fn send_key_event(&self, key: KeyEvent) {
        if let Some(pane) = self.active_pane() {
            with_app(|app| app.input(Input::Key { pane, key }));
        }
    }

    /// The pane keys go to.
    pub(super) fn active_pane(&self) -> Option<PaneId> {
        let window = self.ivars().window;
        with_app(|app| app.mirror.active_pane(window)).flatten()
    }

    pub(super) fn send_mouse(&self, event: &NSEvent, action: mouse::Action, button: Option<mouse::Button>) {
        let mods = keys::mods(event.modifierFlags());
        let point = self.pixel_point(event);
        with_app(|app| {
            let Some((pane, x, y)) = self.pane_at(app, point) else { return };
            if app.mirror.overlay(pane).is_some_and(|o| o.mouse_tracking) {
                app.input(Input::Mouse { pane, mouse: MouseEvent { action, button, mods, x, y } });
            }
        });
    }
}

/// Labels for pane select, as in Lucas's WezTerm setup.
const PANE_LABELS: &str = "asdfghjkl;";

impl TerminalView {
    /// Labels the visible panes; the next key picks one.
    pub(super) fn start_pane_select(&self) {
        let window = self.ivars().window;
        let Some(panes) =
            with_app(|app| app.mirror.window(window).map(|w| w.shown().map(|(id, _)| id).collect::<Vec<_>>()))
                .flatten()
        else {
            return;
        };
        *self.ivars().pane_labels.borrow_mut() = PANE_LABELS.chars().zip(panes).collect();
        self.ivars().overlay_dirty.set(true);
        self.request_frame();
    }

    /// While picking a pane, takes the key: a label activates its pane, and
    /// any other key cancels. Returns whether it took the key.
    fn pick_pane(&self, event: &NSEvent) -> bool {
        let labels = std::mem::take(&mut *self.ivars().pane_labels.borrow_mut());
        if labels.is_empty() {
            return false;
        }
        let typed = event.charactersIgnoringModifiers().and_then(|s| s.to_string().chars().next());
        let code = event.keyCode();
        with_app(|app| {
            app.swallowed.push(code);
            if let Some(&(_, pane)) = labels.iter().find(|(label, _)| Some(*label) == typed) {
                app.request(Command::ActivatePane { pane });
            }
        });
        self.ivars().overlay_dirty.set(true);
        self.request_frame();
        true
    }
}

/// The search bar's text: the mode, the needle with a block for a cursor,
/// then where search is.
fn search_bar(search: &SearchStatus) -> String {
    let mode = if search.regex { "Regex" } else { "Search" };
    let count = match search.current {
        _ if search.invalid => "invalid".to_owned(),
        Some(current) => format!("{current}/{}", search.total),
        None => format!("{} found", search.total),
    };
    format!(" {mode}: {}\u{2588}  {count}", search.needle)
}

/// A line across the top that says why the config file is not in effect.
fn banner(error: &str, config: &Config, layout: Layout) -> Line {
    let theme = &config.theme;
    let mut line = Line::new(0.0, 0.0, layout.width as f32, rgb(theme.ansi[1]));
    let fits = (layout.width / layout.area.cell_width) as usize;
    let text: String = format!(" {error}").chars().take(fits).collect();
    line.push_str(&text, rgb(theme.background), BOLD);
    line
}

const BOLD: CellStyle = CellStyle {
    bold: true,
    italic: false,
    faint: false,
    underline: false,
    strikethrough: false,
    blink: false,
    wide: false,
};

/// A line of `stroke` just outside a box of `size` at the origin, so it hides
/// no cell of the box.
fn outline([w, h]: [f32; 2], stroke: f32, color: [u8; 4]) -> [RectInstance; 4] {
    [
        RectInstance::new([-stroke, -stroke], [w + 2.0 * stroke, stroke], color),
        RectInstance::new([-stroke, h], [w + 2.0 * stroke, stroke], color),
        RectInstance::new([-stroke, 0.0], [stroke, h], color),
        RectInstance::new([w, 0.0], [stroke, h], color),
    ]
}

/// Panes without the keyboard, as WezTerm's default `inactive_pane_hsb`.
const INACTIVE: Tint = Tint { saturation: 0.9, brightness: 0.8 };

fn rgb([r, g, b]: config::Rgb) -> Rgb {
    Rgb { r, g, b }
}

/// The text of an NSString or NSAttributedString from the input system.
fn string_of(object: &AnyObject) -> String {
    if let Some(s) = object.downcast_ref::<NSString>() {
        s.to_string()
    } else if let Some(s) = object.downcast_ref::<NSAttributedString>() {
        s.string().to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ivars_fit_objc2s_alignment() {
        // objc2 panics when the view class is made if its ivars align past 8
        // bytes, as a `u128` does.
        assert!(align_of::<Ivars>() <= 8);
    }

    #[test]
    fn the_search_bar_names_its_mode() {
        let text = SearchStatus { needle: "ab".into(), current: Some(2), total: 5, regex: false, invalid: false };
        assert_eq!(search_bar(&text), " Search: ab\u{2588}  2/5");
        let regex = SearchStatus { needle: "a+".into(), regex: true, ..SearchStatus::default() };
        assert_eq!(search_bar(&regex), " Regex: a+\u{2588}  0 found");
        let invalid = SearchStatus { needle: "(".into(), regex: true, invalid: true, ..SearchStatus::default() };
        assert_eq!(search_bar(&invalid), " Regex: (\u{2588}  invalid");
    }
}
