//! What a key binding runs in a window.

use libghostty_vt::key::{self, Mods};
use objc2::MainThreadOnly;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypeString,
    NSWorkspace,
};
use objc2_foundation::{NSString, NSURL};

use super::app;
use super::state::{self, with_app};
use super::view::TerminalView;
use crate::keys::Action;
use crate::mux::{Axis, PaneId, Place, PlaceChange};
use crate::proto::{Command, KeyEvent, Program};

impl TerminalView {
    pub(super) fn run_action(&self, action: Action) {
        log::debug!("running {action:?}");
        let window = self.mux_window();
        let pane = self.active_pane();
        // What the action asks of the server about the active pane.
        let on_pane = |command: fn(PaneId) -> Command| {
            if let Some(pane) = pane {
                with_app(|app| app.request(command(pane)));
            }
        };
        match action {
            Action::Send { text } => {
                if let Some(pane) = pane {
                    with_app(|app| app.request(Command::SendText { pane, text, paste: false }));
                }
            }
            Action::SendKey { key: chord } => {
                let (key, mods, unshifted) = chord.encoding();
                // A key with no command or control types its character.
                let text = unshifted
                    .filter(|_| !mods.intersects(Mods::CTRL | Mods::SUPER))
                    .map(|c| if mods.contains(Mods::SHIFT) { c.to_ascii_uppercase() } else { c }.to_string());
                let consumed = if text.is_some() { mods & Mods::SHIFT } else { Mods::empty() };
                self.send_key_event(KeyEvent { key, action: key::Action::Press, mods, consumed, text, unshifted });
            }
            Action::Paste => self.paste_clipboard(),
            Action::Quit => NSApplication::sharedApplication(self.mtm()).terminate(None),
            Action::IncreaseFontSize => set_font_size(|size, _| size * 1.1),
            Action::DecreaseFontSize => set_font_size(|size, _| size / 1.1),
            Action::ResetFontSize => set_font_size(|_, configured| configured),
            Action::ReloadConfig => state::reload_config(),
            Action::ToggleFullscreen => {
                if let Some(window) = self.window() {
                    window.toggleFullScreen(None);
                }
            }
            Action::NewTab => _ = with_app(|app| app.request(Command::NewTab { window, program: Program::default() })),
            Action::CloseTab { confirm } => {
                with_app(|app| app.request_confirmed("Close this tab?", Command::CloseTab { window, confirm }));
            }
            Action::ActivateTab { index } => {
                with_app(|app| {
                    let count = app.mirror.window(window).map_or(0, |w| w.tabs.len());
                    if let Some(index) = index.resolve(count) {
                        app.request(Command::ActivateTab { window, index });
                    }
                });
            }
            Action::ToggleTabBar => {
                with_app(|app| app.tab_bar = !app.tab_bar);
                state::views().iter().for_each(|view| view.relayout());
            }
            Action::NewWindow => {
                let cwd = with_app(|app| app.mirror.active_cwd(window)).flatten();
                app::open_window(Program { command: None, cwd });
            }
            Action::PopPane => on_pane(|pane| Command::PopPane { pane }),
            Action::PopTab => _ = with_app(|app| app.request(Command::PopTab { window })),
            Action::SplitRight | Action::SplitDown => {
                let axis = if action == Action::SplitRight { Axis::Row } else { Axis::Column };
                if let Some(pane) = pane {
                    let program = Program::default();
                    with_app(|app| app.request(Command::Split { pane, axis, percent: None, program }));
                }
            }
            Action::ClosePane { confirm } => {
                if let Some(pane) = pane {
                    with_app(|app| app.request_confirmed("Close this pane?", Command::ClosePane { pane, confirm }));
                }
            }
            Action::FocusPane { direction } => {
                if let Some(pane) = pane {
                    with_app(|app| app.request(Command::ActivateDirection { pane, direction }));
                }
            }
            Action::ResizePane { direction, cells } => {
                if let Some(pane) = pane {
                    with_app(|app| app.request(Command::ResizePane { pane, direction, cells }));
                }
            }
            Action::ToggleZoom => on_pane(|pane| Command::ToggleZoom { pane }),
            Action::RotatePanes => _ = with_app(|app| app.request(Command::RotatePanes { window })),
            Action::PaneSelect => self.start_pane_select(),
            Action::Copy => on_pane(|pane| Command::Copy { pane }),
            Action::CopyMode => on_pane(|pane| Command::CopyMode { pane }),
            Action::Search => on_pane(|pane| Command::Search { pane }),
            Action::QuickSelect => self.start_quick_select(false),
            Action::OpenUrl => self.start_quick_select(true),
            Action::ToggleFloating => _ = with_app(|app| app.request(Command::ToggleFloats { window })),
            Action::NewFloating { anchor, width, height } => {
                if let Some(pane) = pane {
                    let place = Place { anchor, width, height, x_offset: 0, y_offset: 0 };
                    let program = Program::default();
                    with_app(|app| app.request(Command::FloatPane { pane, place, hidden: false, program }));
                }
            }
            Action::CycleFloating => _ = with_app(|app| app.request(Command::CycleFloats { window })),
            Action::MovePane { direction, cells } => {
                if let Some(pane) = pane {
                    with_app(|app| app.request(Command::MovePane { pane, direction, cells }));
                }
            }
            Action::AnchorPane { anchor } => {
                if let Some(pane) = pane {
                    let change = PlaceChange {
                        anchor: Some(anchor),
                        x_offset: Some(0),
                        y_offset: Some(0),
                        ..Default::default()
                    };
                    with_app(|app| app.request(Command::PlacePane { pane, change }));
                }
            }
            // The matcher runs these itself.
            Action::KeyTable { .. } | Action::PopTable => {}
        }
    }

    pub(super) fn paste_clipboard(&self) {
        if let Some(pane) = self.active_pane() {
            self.paste_from(&NSPasteboard::generalPasteboard(), pane);
        }
    }

    /// Pastes what `pasteboard` holds into `pane`: the paths of its files,
    /// escaped for a shell, else its text.
    pub(super) fn paste_from(&self, pasteboard: &NSPasteboard, pane: PaneId) -> bool {
        let Some(text) = file_paths(pasteboard).or_else(|| {
            // SAFETY: a constant AppKit defines.
            pasteboard.stringForType(unsafe { NSPasteboardTypeString }).map(|text| text.to_string())
        }) else {
            return false;
        };
        self.restart_blink();
        with_app(|app| app.request(Command::Paste { pane, text }));
        true
    }
}

/// The files on `pasteboard` as shell words, as a drop or a Finder copy holds
/// them; its text is then only their names.
fn file_paths(pasteboard: &NSPasteboard) -> Option<String> {
    let paths: Vec<String> = pasteboard
        .pasteboardItems()?
        .iter()
        // SAFETY: a constant AppKit defines.
        .filter_map(|item| item.stringForType(unsafe { NSPasteboardTypeFileURL }))
        .filter_map(|url| NSURL::URLWithString(&url)?.path())
        .map(|path| shell_escaped(&path.to_string()))
        .collect();
    (!paths.is_empty()).then(|| paths.join(" "))
}

/// `path` as one shell word: a backslash before anything a shell would read
/// otherwise.
fn shell_escaped(path: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c) || !(c.is_ascii() || c.is_whitespace());
    let mut escaped = String::with_capacity(path.len());
    for c in path.chars() {
        if !plain(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Sets the font size from the current and the configured one. Windows keep
/// their size and fit more or fewer cells.
fn set_font_size(size: impl FnOnce(f64, f64) -> f64) {
    with_app(|app| {
        app.font_size = size(app.font_size, app.config().font.size).clamp(4.0, 200.0);
        app.load_fonts();
    });
    state::views().iter().for_each(|view| view.relayout());
}

pub(super) fn set_clipboard(text: &str) {
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    // SAFETY: a constant AppKit defines.
    pasteboard.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
}

/// Opens a URL in its default app.
pub(super) fn open_url(url: &str) {
    match NSURL::URLWithString(&NSString::from_str(url)) {
        Some(nsurl) => {
            if !NSWorkspace::sharedWorkspace().openURL(&nsurl) {
                log::warn!("opening {url} failed");
            }
        }
        None => log::warn!("not a URL: {url}"),
    }
}

/// An alert with a confirm and a cancel button.
pub(super) fn alert(mtm: objc2::MainThreadMarker, message: &str, detail: &str, confirm: &str) -> bool {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(message));
    alert.setInformativeText(&NSString::from_str(detail));
    alert.addButtonWithTitle(&NSString::from_str(confirm));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    alert.runModal() == NSAlertFirstButtonReturn
}

#[cfg(test)]
mod tests {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypeString};
    use objc2_foundation::NSString;

    use super::{file_paths, shell_escaped};

    #[test]
    fn a_copied_file_pastes_as_its_path_not_its_name() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        pasteboard.clearContents();
        assert_eq!(file_paths(&pasteboard), None);
        let url = NSString::from_str("file:///Users/l/Desktop/Shot%2016.40.png");
        // SAFETY: constants AppKit defines.
        unsafe {
            pasteboard.setString_forType(&url, NSPasteboardTypeFileURL);
            pasteboard.setString_forType(&NSString::from_str("Shot 16.40.png"), NSPasteboardTypeString);
        }
        assert_eq!(file_paths(&pasteboard).as_deref(), Some("/Users/l/Desktop/Shot\\ 16.40.png"));
    }

    #[test]
    fn a_path_is_escaped_into_one_shell_word() {
        assert_eq!(
            shell_escaped("/Users/l/Desktop/Shot 16.40.11 (1)\u{202f}PM's.png"),
            "/Users/l/Desktop/Shot\\ 16.40.11\\ \\(1\\)\\\u{202f}PM\\'s.png"
        );
        assert_eq!(shell_escaped("/tmp/café~$x.png"), "/tmp/café\\~\\$x.png");
    }
}
