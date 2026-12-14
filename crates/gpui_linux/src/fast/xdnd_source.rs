//! X11 drag source (XDND version 5) for `PlatformWindow::start_external_drag`.
//!
//! The drag runs while the button that started it is still held, so the X server keeps an
//! implicit pointer grab on our window. A timer polls the pointer every [`TICK`], walks the
//! window tree under it to the nearest `XdndAware` window, and drives the protocol: `XdndEnter`
//! / `XdndPosition` / `XdndLeave` while moving, `XdndDrop` on release over an accepting target.
//! `XdndStatus`, `XdndFinished` and `SelectionRequest`s for `XdndSelection` arrive through the
//! client's event loop and are consumed by [`handle_event`]. Dropping on one of our own windows
//! goes through the same protocol, so the window receives an ordinary `FileDropEvent`.
//!
//! The suggested action is `XdndActionMove` while Shift is held and `XdndActionCopy`
//! otherwise; the target may pick another one in its `XdndStatus`.

use std::time::{Duration, Instant};

use calloop::{RegistrationToken, timer::TimeoutAction, timer::Timer};
use gpui::{ExternalDragPayload, FileDropEvent, PlatformInput};
use gpui_util::ResultExt as _;
use http_client::Url;
use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            self, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt as _, EventMask,
            KeyButMask, PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
            SelectionRequestEvent,
        },
    },
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};

use crate::linux::{X11Client, X11WindowStatePtr};

const TICK: Duration = Duration::from_millis(16);
const FINISH_TIMEOUT: Duration = Duration::from_secs(5);
const DRAG_TIMEOUT: Duration = Duration::from_secs(600);
const XDND_VERSION: u32 = 5;

struct Atoms {
    uri_list: u32,
    text_plain_utf8: u32,
    text_plain: u32,
    utf8_string: u32,
    targets: u32,
    action_move: u32,
}

impl Atoms {
    fn intern(xcb: &XCBConnection) -> Option<Self> {
        let intern = |name: &str| -> Option<u32> {
            xcb.intern_atom(false, name.as_bytes())
                .ok()?
                .reply()
                .ok()
                .map(|reply| reply.atom)
        };
        Some(Self {
            uri_list: intern("text/uri-list")?,
            text_plain_utf8: intern("text/plain;charset=utf-8")?,
            text_plain: intern("text/plain")?,
            utf8_string: intern("UTF8_STRING")?,
            targets: intern("TARGETS")?,
            action_move: intern("XdndActionMove")?,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    window: xproto::Window,
    version: u32,
}

/// One outbound drag in progress, owned by `X11ClientState::xdnd_source`.
pub(crate) struct XdndSource {
    source: xproto::Window,
    window: X11WindowStatePtr,
    uri_list: Vec<u8>,
    plain_paths: Vec<u8>,
    atoms: Atoms,
    target: Option<Target>,
    accepted: bool,
    awaiting_status: bool,
    last_position: Option<(i16, i16, u32)>,
    dropped_at: Option<Instant>,
    started_at: Instant,
    timer: Option<RegistrationToken>,
}

/// Starts a drag for `payload` from `window`. Returns `false` when nothing can be dragged.
pub(crate) fn start(window: &X11WindowStatePtr, payload: &ExternalDragPayload) -> bool {
    let ExternalDragPayload::Files(paths) = payload;
    let urls: Vec<Url> = paths
        .entries()
        .iter()
        .filter_map(|(path, _)| Url::from_file_path(path).ok())
        .collect();
    if urls.is_empty() {
        return false;
    }
    let Some(client) = window.state.borrow().client.get_client() else {
        return false;
    };
    let Some(atoms) = Atoms::intern(&window.xcb) else {
        return false;
    };
    let uri_list = urls.iter().fold(String::new(), |mut list, url| {
        list.push_str(url.as_str());
        list.push_str("\r\n");
        list
    });
    let plain_paths = paths
        .entries()
        .iter()
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");

    finish(&client);
    let mut state = client.0.borrow_mut();
    let selection = state.atoms.XdndSelection;
    if window
        .xcb
        .set_selection_owner(window.x_window, selection, x11rb::CURRENT_TIME)
        .log_err()
        .is_none()
    {
        return false;
    }
    window.xcb.flush().log_err();
    let this = std::rc::Rc::downgrade(&client.0);
    let timer = state
        .loop_handle
        .insert_source(Timer::from_duration(TICK), move |_, (), _| {
            match this.upgrade() {
                Some(client) => tick(&X11Client(client)),
                None => TimeoutAction::Drop,
            }
        })
        .log_err();
    state.xdnd_source = Some(XdndSource {
        source: window.x_window,
        window: window.clone(),
        uri_list: uri_list.into_bytes(),
        plain_paths: plain_paths.into_bytes(),
        atoms,
        target: None,
        accepted: false,
        awaiting_status: false,
        last_position: None,
        dropped_at: None,
        started_at: Instant::now(),
        timer,
    });
    true
}

fn tick(client: &X11Client) -> TimeoutAction {
    let outcome = {
        let mut state = client.0.borrow_mut();
        let xcb = state.xcb_connection.clone();
        let root = xcb.setup().roots[state.x_root_index].root;
        let xdnd = XdndAtoms::from(&state.atoms);
        let Some(source) = state.xdnd_source.as_mut() else {
            return TimeoutAction::Drop;
        };
        step(&xcb, root, &xdnd, source)
    };
    match outcome {
        Step::Continue => TimeoutAction::ToDuration(TICK),
        Step::Finish => {
            finish(client);
            TimeoutAction::Drop
        }
    }
}

enum Step {
    Continue,
    Finish,
}

#[derive(Clone, Copy)]
struct XdndAtoms {
    aware: u32,
    enter: u32,
    position: u32,
    leave: u32,
    drop: u32,
    action_copy: u32,
}

impl From<&crate::linux::XcbAtoms> for XdndAtoms {
    fn from(atoms: &crate::linux::XcbAtoms) -> Self {
        Self {
            aware: atoms.XdndAware,
            enter: atoms.XdndEnter,
            position: atoms.XdndPosition,
            leave: atoms.XdndLeave,
            drop: atoms.XdndDrop,
            action_copy: atoms.XdndActionCopy,
        }
    }
}

fn step(
    xcb: &XCBConnection,
    root: xproto::Window,
    xdnd: &XdndAtoms,
    source: &mut XdndSource,
) -> Step {
    if let Some(dropped_at) = source.dropped_at {
        return if dropped_at.elapsed() > FINISH_TIMEOUT {
            Step::Finish
        } else {
            Step::Continue
        };
    }
    if source.started_at.elapsed() > DRAG_TIMEOUT {
        leave(xcb, xdnd, source);
        return Step::Finish;
    }
    let Some(pointer) = xcb
        .query_pointer(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        leave(xcb, xdnd, source);
        return Step::Finish;
    };
    let held = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
    if !pointer.mask.intersects(held) {
        if let Some(target) = source.target
            && source.accepted
        {
            send(
                xcb,
                target.window,
                xdnd.drop,
                [source.source, 0, x11rb::CURRENT_TIME, 0, 0],
            );
            source.dropped_at = Some(Instant::now());
            return Step::Continue;
        }
        leave(xcb, xdnd, source);
        return Step::Finish;
    }

    let target = find_target(xcb, root, xdnd.aware, pointer.root_x, pointer.root_y);
    if target != source.target {
        leave(xcb, xdnd, source);
        if let Some(target) = target {
            let version = target.version.min(XDND_VERSION);
            send(
                xcb,
                target.window,
                xdnd.enter,
                [
                    source.source,
                    version << 24,
                    source.atoms.uri_list,
                    source.atoms.text_plain_utf8,
                    source.atoms.text_plain,
                ],
            );
        }
        source.target = target;
    }
    let Some(target) = source.target else {
        xcb.flush().log_err();
        return Step::Continue;
    };
    let action = if pointer.mask.contains(KeyButMask::SHIFT) {
        source.atoms.action_move
    } else {
        xdnd.action_copy
    };
    let position = (pointer.root_x, pointer.root_y, action);
    if !source.awaiting_status && source.last_position != Some(position) {
        let coordinates =
            (u32::from(pointer.root_x as u16) << 16) | u32::from(pointer.root_y as u16);
        send(
            xcb,
            target.window,
            xdnd.position,
            [source.source, 0, coordinates, x11rb::CURRENT_TIME, action],
        );
        source.awaiting_status = true;
        source.last_position = Some(position);
    }
    xcb.flush().log_err();
    Step::Continue
}

fn leave(xcb: &XCBConnection, xdnd: &XdndAtoms, source: &mut XdndSource) {
    if let Some(target) = source.target.take() {
        send(xcb, target.window, xdnd.leave, [source.source, 0, 0, 0, 0]);
        xcb.flush().log_err();
    }
    source.accepted = false;
    source.awaiting_status = false;
    source.last_position = None;
}

/// Descends from the root through the windows under the pointer to the first `XdndAware` one.
fn find_target(
    xcb: &XCBConnection,
    root: xproto::Window,
    aware: u32,
    x: i16,
    y: i16,
) -> Option<Target> {
    let mut window = root;
    for _ in 0..32 {
        let child = xcb
            .translate_coordinates(root, window, x, y)
            .ok()?
            .reply()
            .ok()?
            .child;
        if child == x11rb::NONE {
            return None;
        }
        window = child;
        let property = xcb
            .get_property(false, window, aware, AtomEnum::ANY, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if let Some(version) = property.value32().and_then(|mut values| values.next())
            && version >= 3
        {
            return Some(Target { window, version });
        }
    }
    None
}

fn send(xcb: &XCBConnection, target: xproto::Window, kind: u32, data: [u32; 5]) {
    let message = ClientMessageEvent {
        format: 32,
        window: target,
        type_: kind,
        data: ClientMessageData::from(data),
        sequence: 0,
        response_type: xproto::CLIENT_MESSAGE_EVENT,
    };
    xcb.send_event(false, target, EventMask::NO_EVENT, message)
        .log_err();
}

/// Ends the drag: stops the timer, releases the state and tells the window the drag ended.
fn finish(client: &X11Client) {
    let source = {
        let mut state = client.0.borrow_mut();
        let Some(mut source) = state.xdnd_source.take() else {
            return;
        };
        if let Some(timer) = source.timer.take() {
            state.loop_handle.remove(timer);
        }
        source
    };
    source
        .window
        .handle_input(PlatformInput::FileDrop(FileDropEvent::Ended));
}

/// Consumes source-side XDND traffic. Returns `true` when `event` was handled here.
pub(crate) fn handle_event(client: &X11Client, event: &Event) -> bool {
    match event {
        Event::ClientMessage(message) => {
            let (status, finished) = {
                let state = client.0.borrow();
                (state.atoms.XdndStatus, state.atoms.XdndFinished)
            };
            if message.type_ != status && message.type_ != finished {
                return false;
            }
            let data = message.data.as_data32();
            let mut state = client.0.borrow_mut();
            let Some(source) = state.xdnd_source.as_mut() else {
                return false;
            };
            if message.window != source.source
                || source.target.is_none_or(|target| target.window != data[0])
            {
                return false;
            }
            if message.type_ == status {
                source.accepted = data[1] & 1 == 1;
                source.awaiting_status = false;
                return true;
            }
            drop(state);
            finish(client);
            true
        }
        Event::SelectionRequest(request) => {
            let state = client.0.borrow();
            if request.selection != state.atoms.XdndSelection {
                return false;
            }
            let xcb = state.xcb_connection.clone();
            let reply = state
                .xdnd_source
                .as_ref()
                .and_then(|source| selection_reply(&xcb, source, request));
            drop(state);
            let property = reply.unwrap_or(x11rb::NONE);
            let notify = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor: request.requestor,
                selection: request.selection,
                target: request.target,
                property,
            };
            xcb.send_event(false, request.requestor, EventMask::NO_EVENT, notify)
                .log_err();
            xcb.flush().log_err();
            true
        }
        _ => false,
    }
}

/// Writes the requested target onto the requestor; returns the property used, if any.
fn selection_reply(
    xcb: &XCBConnection,
    source: &XdndSource,
    request: &SelectionRequestEvent,
) -> Option<u32> {
    let property = if request.property == x11rb::NONE {
        request.target
    } else {
        request.property
    };
    let atoms = &source.atoms;
    if request.target == atoms.targets {
        let targets = [
            atoms.targets,
            atoms.uri_list,
            atoms.text_plain_utf8,
            atoms.text_plain,
            atoms.utf8_string,
        ];
        xcb.change_property32(
            PropMode::REPLACE,
            request.requestor,
            property,
            AtomEnum::ATOM,
            &targets,
        )
        .ok()?;
        return Some(property);
    }
    let bytes = if request.target == atoms.uri_list {
        &source.uri_list
    } else if [atoms.text_plain_utf8, atoms.text_plain, atoms.utf8_string].contains(&request.target)
    {
        &source.plain_paths
    } else {
        return None;
    };
    xcb.change_property8(
        PropMode::REPLACE,
        request.requestor,
        property,
        request.target,
        bytes,
    )
    .ok()?;
    Some(property)
}
