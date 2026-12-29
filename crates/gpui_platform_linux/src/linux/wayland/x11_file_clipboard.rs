//! Keeps the X11 CLIPBOARD in step with the Wayland file clipboard.
//!
//! On UOS/DDE, `dde-clipboard-daemon` takes the X11 selection over after a Wayland copy and
//! republishes only some MIME types, dropping `text/uri-list`; XWayland programs (WeChat,
//! WeCom) then paste the path as text instead of the files. Writing the same files on the
//! X11 selection too, and taking the selection back when the daemon republished our list,
//! keeps every MIME type available to those programs.

use std::{
    sync::{OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

use x11rb::{
    connection::Connection as _,
    protocol::{
        Event,
        xproto::{
            self, Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
            SelectionNotifyEvent, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::clipboard::GNOME_COPIED_FILES;

const NONE: u32 = 0;
const RETAKE_DELAY: Duration = Duration::from_millis(900);
const POLL_INTERVAL: Duration = Duration::from_millis(40);
const CHECK_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_RETAKES: u8 = 3;

enum Job {
    Files(Vec<(String, Vec<u8>)>),
    Clear,
}

static SENDER: OnceLock<mpsc::Sender<Job>> = OnceLock::new();

/// Offers `files` (MIME type and bytes) on the X11 clipboard.
pub(crate) fn set_files(files: Vec<(String, Vec<u8>)>) {
    if files.is_empty() {
        return;
    }
    send(Job::Files(files));
}

/// Drops the selection if it is still ours.
pub(crate) fn clear() {
    send(Job::Clear);
}

fn send(job: Job) {
    if let Some(sender) = sender() {
        let _ = sender.send(job);
    }
}

fn sender() -> Option<&'static mpsc::Sender<Job>> {
    if let Some(sender) = SENDER.get() {
        return Some(sender);
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_none() || std::env::var_os("DISPLAY").is_none() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    if thread::Builder::new()
        .name("gpui-x11-file-clipboard".to_owned())
        .spawn(move || run(rx))
        .is_err()
    {
        return None;
    }
    let _ = SENDER.set(tx);
    SENDER.get()
}

fn atom(conn: &RustConnection, name: &str) -> Option<Atom> {
    Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
}

fn new_window(conn: &RustConnection) -> Option<(u32, u16)> {
    let screen = conn.setup().roots.first()?;
    let window = conn.generate_id().ok()?;
    conn.create_window(
        0,
        window,
        screen.root,
        -10,
        -10,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .ok()?;
    Some((window, conn.setup().roots.len() as u16))
}

fn run(rx: mpsc::Receiver<Job>) {
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return;
    };
    let Some((window, _)) = new_window(&conn) else {
        return;
    };
    let Some(clipboard) = atom(&conn, "CLIPBOARD") else {
        return;
    };
    let Some(targets) = atom(&conn, "TARGETS") else {
        return;
    };

    let mut offered: Vec<(Atom, Vec<u8>)> = Vec::new();
    let mut gnome: Option<(Atom, Vec<u8>)> = None;
    let mut copied_at: Option<Instant> = None;
    let mut retake_at: Option<Instant> = None;
    let mut retakes_left: u8 = 0;

    loop {
        while let Ok(job) = rx.try_recv() {
            match job {
                Job::Files(files) => {
                    offered.clear();
                    gnome = None;
                    for (name, bytes) in files {
                        let Some(a) = atom(&conn, &name) else { continue };
                        if name == GNOME_COPIED_FILES {
                            gnome = Some((a, bytes.clone()));
                        }
                        offered.push((a, bytes));
                    }
                    if offered.is_empty() {
                        continue;
                    }
                    let _ = conn.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME);
                    let _ = conn.flush();
                    copied_at = Some(Instant::now());
                    retake_at = None;
                    retakes_left = MAX_RETAKES;
                }
                Job::Clear => {
                    offered.clear();
                    gnome = None;
                    retake_at = None;
                    retakes_left = 0;
                    let ours = conn
                        .get_selection_owner(clipboard)
                        .ok()
                        .and_then(|cookie| cookie.reply().ok())
                        .is_some_and(|reply| reply.owner == window);
                    if ours {
                        let _ = conn.set_selection_owner(NONE, clipboard, x11rb::CURRENT_TIME);
                        let _ = conn.flush();
                    }
                }
            }
        }

        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::SelectionRequest(request))) => {
                    answer(&conn, &request, clipboard, targets, &offered);
                }
                Ok(Some(Event::SelectionClear(clear))) => {
                    if clear.selection == clipboard
                        && copied_at.is_some_and(|at| at.elapsed() < Duration::from_secs(10))
                        && retakes_left > 0
                        && retake_at.is_none()
                    {
                        retake_at = Some(Instant::now() + RETAKE_DELAY);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return,
            }
        }

        if let Some(at) = retake_at
            && Instant::now() >= at
        {
            retake_at = None;
            retakes_left = retakes_left.saturating_sub(1);
            if let Some((gnome_atom, expected)) = gnome.as_ref()
                && selection_matches(clipboard, *gnome_atom, expected)
            {
                let _ = conn.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME);
                let _ = conn.flush();
                copied_at = Some(Instant::now());
            }
        }

        thread::sleep(POLL_INTERVAL);
    }
}

fn answer(
    conn: &RustConnection,
    request: &xproto::SelectionRequestEvent,
    clipboard: Atom,
    targets: Atom,
    offered: &[(Atom, Vec<u8>)],
) {
    let mut property = NONE;
    if request.selection == clipboard {
        let prop = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        if request.target == targets {
            let atoms: Vec<u32> = offered.iter().map(|(atom, _)| *atom).collect();
            if conn
                .change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    prop,
                    AtomEnum::ATOM,
                    &atoms,
                )
                .is_ok()
            {
                property = prop;
            }
        } else if let Some((_, bytes)) = offered.iter().find(|(atom, _)| *atom == request.target)
            && conn
                .change_property8(PropMode::REPLACE, request.requestor, prop, request.target, bytes)
                .is_ok()
        {
            property = prop;
        }
    }
    let event = SelectionNotifyEvent {
        response_type: xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: request.time,
        requestor: request.requestor,
        selection: request.selection,
        target: request.target,
        property,
    };
    let _ = conn.send_event(false, request.requestor, EventMask::NO_EVENT, event);
    let _ = conn.flush();
}

/// True when the current CLIPBOARD owner offers the given GNOME copied-files bytes.
fn selection_matches(clipboard: Atom, gnome_atom: Atom, expected: &[u8]) -> bool {
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return false;
    };
    let Some((window, _)) = new_window(&conn) else {
        return false;
    };
    let Some(prop) = atom(&conn, "GPUI_CLIPBOARD_CHECK") else {
        return false;
    };
    if conn
        .convert_selection(window, clipboard, gnome_atom, prop, x11rb::CURRENT_TIME)
        .is_err()
    {
        return false;
    }
    let _ = conn.flush();

    let deadline = Instant::now() + CHECK_TIMEOUT;
    let mut value_property = None;
    while Instant::now() < deadline {
        match conn.poll_for_event() {
            Ok(Some(Event::SelectionNotify(notify)))
                if notify.requestor == window && notify.target == gnome_atom =>
            {
                if notify.property != NONE {
                    value_property = Some(notify.property);
                }
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return false,
        }
    }
    let Some(property) = value_property else {
        return false;
    };
    let Some(reply) = conn
        .get_property(true, window, property, AtomEnum::ANY, 0, 1 << 20)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    trim_end(&reply.value) == trim_end(expected)
}

fn trim_end(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'\n' | b'\r' | b' ' | b'\t') {
        end -= 1;
    }
    &bytes[..end]
}
