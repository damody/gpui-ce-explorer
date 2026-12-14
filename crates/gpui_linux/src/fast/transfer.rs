//! Raw clipboard formats for `Platform::write_clipboard_formats`, `clipboard_format_types` and
//! `read_clipboard_format` on Wayland and X11.
//!
//! File managers exchange file lists through MIME targets that `ClipboardItem` cannot carry
//! (`x-special/gnome-copied-files`, `text/uri-list`, `application/x-kde-cutselection`). The
//! payloads are kept by the connection's clipboard and served for each requested target; the
//! plain-text target, when present, also becomes the text `read_from_clipboard` returns.

use gpui::ClipboardItem;

use crate::linux::DisplayConnection;

/// Raw payloads held by the Wayland clipboard while it owns a `write_clipboard_formats` selection.
#[derive(Default)]
pub(crate) struct ClipboardFormats(pub(crate) Option<Vec<(String, Vec<u8>)>>);

impl ClipboardFormats {
    pub(crate) fn clear(this: &mut Self) {
        this.0 = None;
    }

    pub(crate) fn bytes(this: &Self, mime_type: &str) -> Option<Vec<u8>> {
        format_bytes(this.0.as_deref(), mime_type)
    }
}

const TEXT_TARGETS: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// Bytes stored for `mime_type`, if the clipboard currently holds raw formats.
pub(crate) fn format_bytes(
    formats: Option<&[(String, Vec<u8>)]>,
    mime_type: &str,
) -> Option<Vec<u8>> {
    formats?
        .iter()
        .find(|(mime, _)| mime == mime_type)
        .map(|(_, bytes)| bytes.clone())
}

fn text_item(formats: &[(String, Vec<u8>)]) -> Option<ClipboardItem> {
    TEXT_TARGETS.iter().find_map(|target| {
        format_bytes(Some(formats), target)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(ClipboardItem::new_string)
    })
}

#[cfg_attr(
    not(any(feature = "wayland", feature = "x11")),
    allow(unused_variables, reason = "headless mode has no clipboard")
)]
pub(crate) fn write_formats(
    connection: &DisplayConnection,
    formats: Vec<(String, Vec<u8>)>,
) -> bool {
    if formats.is_empty() {
        return false;
    }
    match connection {
        DisplayConnection::Headless(_) => false,
        #[cfg(feature = "wayland")]
        DisplayConnection::Wayland(connection) => wayland::write(connection, formats),
        #[cfg(feature = "x11")]
        DisplayConnection::X11(connection) => x11::write(connection, formats),
    }
}

pub(crate) fn format_types(connection: &DisplayConnection) -> Vec<String> {
    match connection {
        DisplayConnection::Headless(_) => Vec::new(),
        #[cfg(feature = "wayland")]
        DisplayConnection::Wayland(connection) => wayland::types(connection),
        #[cfg(feature = "x11")]
        DisplayConnection::X11(connection) => x11::types(connection),
    }
}

#[cfg_attr(
    not(any(feature = "wayland", feature = "x11")),
    allow(unused_variables, reason = "headless mode has no clipboard")
)]
pub(crate) fn read_format(connection: &DisplayConnection, mime_type: &str) -> Option<Vec<u8>> {
    match connection {
        DisplayConnection::Headless(_) => None,
        #[cfg(feature = "wayland")]
        DisplayConnection::Wayland(connection) => wayland::read(connection, mime_type),
        #[cfg(feature = "x11")]
        DisplayConnection::X11(connection) => x11::read(connection, mime_type),
    }
}

#[cfg(feature = "wayland")]
mod wayland {
    use gpui::ClipboardItem;

    use super::ClipboardFormats;
    use crate::linux::{DataSourceKind, WaylandConnection};

    pub(super) fn write(connection: &WaylandConnection, formats: Vec<(String, Vec<u8>)>) -> bool {
        let mut state = connection.0.borrow_mut();
        let (Some(data_device_manager), Some(data_device)) = (
            state.globals.data_device_manager.clone(),
            state.data_device.clone(),
        ) else {
            return false;
        };
        if state.mouse_focused_window.is_none() && state.keyboard_focused_window.is_none() {
            log::warn!("Skipping Wayland clipboard formats: no window has focus");
            return false;
        }
        let Some(serial) = state.serial_tracker.selection_serial() else {
            log::warn!("Skipping Wayland clipboard formats: no input serial received yet");
            return false;
        };
        let data_source =
            data_device_manager.create_data_source(&state.globals.qh, DataSourceKind::Clipboard);
        for (mime_type, _) in &formats {
            data_source.offer(mime_type.clone());
        }
        data_source.offer(state.clipboard.self_mime());
        let text = super::text_item(&formats);
        state
            .clipboard
            .set(text.unwrap_or_else(|| ClipboardItem::new_string(String::new())));
        state.clipboard.formats = ClipboardFormats(Some(formats));
        data_device.set_selection(Some(&data_source), serial.as_raw());
        true
    }

    pub(super) fn types(connection: &WaylandConnection) -> Vec<String> {
        let state = connection.0.borrow();
        let clipboard = &state.clipboard;
        let Some(offer) = clipboard.current_offer.as_ref() else {
            return Vec::new();
        };
        if offer.has_mime_type(&clipboard.self_mime()) {
            return clipboard
                .formats
                .0
                .as_ref()
                .map(|formats| formats.iter().map(|(mime, _)| mime.clone()).collect())
                .unwrap_or_default();
        }
        offer.mime_types.clone()
    }

    pub(super) fn read(connection: &WaylandConnection, mime_type: &str) -> Option<Vec<u8>> {
        let state = connection.0.borrow();
        let clipboard = &state.clipboard;
        let offer = clipboard.current_offer.as_ref()?;
        if offer.has_mime_type(&clipboard.self_mime()) {
            return super::format_bytes(clipboard.formats.0.as_deref(), mime_type);
        }
        if !offer.has_mime_type(mime_type) {
            return None;
        }
        offer.read_bytes(&clipboard.connection, mime_type)
    }
}

#[cfg(feature = "x11")]
mod x11 {
    use gpui::ClipboardItem;
    use x11rb::protocol::xproto::ConnectionExt as _;

    use crate::linux::{
        X11Connection,
        x11::clipboard::{ClipboardData, ClipboardKind, WaitConfig},
    };

    pub(super) fn write(connection: &X11Connection, formats: Vec<(String, Vec<u8>)>) -> bool {
        let mut state = connection.0.borrow_mut();
        let inner = &state.clipboard.inner;
        let mut data = Vec::with_capacity(formats.len() + 1);
        for (mime_type, bytes) in &formats {
            let Some(format) = intern(inner, mime_type) else {
                return false;
            };
            data.push(ClipboardData {
                bytes: bytes.clone(),
                format,
            });
        }
        let text = super::text_item(&formats);
        if let Some(text) = text.as_ref().and_then(ClipboardItem::text) {
            // Terminals and toolkits that only ask for UTF8_STRING still get the paths.
            data.push(ClipboardData {
                bytes: text.into_bytes(),
                format: inner.atoms.UTF8_STRING,
            });
        }
        if let Err(error) = inner.write(data, ClipboardKind::Clipboard, WaitConfig::None) {
            log::warn!("X11: failed to write clipboard formats: {error}");
            return false;
        }
        state.clipboard_item = text;
        true
    }

    pub(super) fn types(connection: &X11Connection) -> Vec<String> {
        let state = connection.0.borrow();
        let inner = &state.clipboard.inner;
        let Ok(reader) = crate::linux::x11::clipboard::XContext::new(&inner.display) else {
            return Vec::new();
        };
        let atoms = match inner.read_single(&reader, ClipboardKind::Clipboard, inner.atoms.TARGETS)
        {
            Ok(data) if data.format == inner.atoms.ATOM => {
                crate::linux::x11::clipboard::Inner::parse_formats(&data.bytes)
            }
            _ => Vec::new(),
        };
        atoms
            .into_iter()
            .filter_map(|atom| inner.query_atom_name(atom).ok())
            .collect()
    }

    pub(super) fn read(connection: &X11Connection, mime_type: &str) -> Option<Vec<u8>> {
        let state = connection.0.borrow();
        let inner = &state.clipboard.inner;
        let format = intern(inner, mime_type)?;
        inner
            .read(&[format], ClipboardKind::Clipboard)
            .ok()
            .map(|data| data.bytes)
    }

    fn intern(inner: &crate::linux::x11::clipboard::Inner, name: &str) -> Option<u32> {
        inner
            .server
            .conn
            .intern_atom(false, name.as_bytes())
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.atom)
    }
}

/// Paths of an inbound file drag. Wayland and X11 file drags carry no OLE-style effect list, so
/// the target may both copy and move and picks the effect itself (same volume moves, otherwise
/// copies). The compositor/XDND action stays Copy so the source never deletes anything.
pub(crate) fn inbound_drop_paths(
    paths: smallvec::SmallVec<[std::path::PathBuf; 2]>,
) -> gpui::ExternalPaths {
    gpui::ExternalPaths::with_metadata(
        paths,
        gpui::ExternalDropMetadata {
            allowed: gpui::ExternalDropEffects {
                copy: true,
                move_item: true,
                link: false,
            },
            ..gpui::ExternalDropMetadata::default()
        },
    )
}
