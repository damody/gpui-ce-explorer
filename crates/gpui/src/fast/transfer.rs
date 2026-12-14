//! Raw clipboard formats and app-initiated file drags.
//!
//! A file manager has to publish and read clipboard targets that `ClipboardItem` cannot carry
//! (`x-special/gnome-copied-files`, `text/uri-list`, `application/x-kde-cutselection`), and has
//! to start a native file drag from its own drag gesture rather than only when the pointer leaves
//! the window. Platforms without support keep the `Platform` defaults and report `false`/empty.

use crate::{App, ExternalDragPayload, FileDragPaths, Window};

impl App {
    /// Takes ownership of the system clipboard with one payload per MIME type, in the given
    /// order of preference. Returns `false` when the platform cannot publish raw formats.
    pub fn write_clipboard_formats(&self, formats: Vec<(String, Vec<u8>)>) -> bool {
        self.platform.write_clipboard_formats(formats)
    }

    /// MIME types currently offered on the system clipboard.
    pub fn clipboard_format_types(&self) -> Vec<String> {
        self.platform.clipboard_format_types()
    }

    /// Reads one MIME type from the system clipboard.
    pub fn read_clipboard_format(&self, mime_type: &str) -> Option<Vec<u8>> {
        self.platform.read_clipboard_format(mime_type)
    }
}

impl Window {
    /// Starts a native outbound file drag for the pointer button that is currently held.
    /// Returns `false` when the platform cannot start one.
    pub fn start_file_drag(&mut self, paths: FileDragPaths) -> bool {
        self.platform_window
            .start_external_drag(&ExternalDragPayload::Files(paths))
    }
}

/// `Platform::write_clipboard_formats` default: the platform cannot publish raw formats.
pub(crate) fn unsupported_write(_formats: Vec<(String, Vec<u8>)>) -> bool {
    false
}

/// `Platform::clipboard_format_types` default.
pub(crate) fn no_types() -> Vec<String> {
    Vec::new()
}

/// `Platform::read_clipboard_format` default.
pub(crate) fn no_format(_mime_type: &str) -> Option<Vec<u8>> {
    None
}
