//! spitfire's control socket — a Unix socket at [`default_socket_path`],
//! newline-delimited JSON, one [`Request`]/[`Response`] pair per
//! connection. Modeled after `niri msg`/`hyprctl`: `spitfirectl` (see
//! `src/bin/spitfirectl.rs`) is a thin client over this.
//!
//! This crate only knows about the wire protocol and socket plumbing — it
//! has no Smithay/Wayland dependency. Turning a [`Request`] into an actual
//! effect on the compositor happens in the `spitfire` crate
//! (`crates/spitfire/src/ipc.rs`), which is the one with access to
//! `SpitfireState`.

mod protocol;

pub use protocol::{Request, Response};

use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
};

fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

/// Where a client should reach spitfire: `$SPITFIRE_SOCKET`, which every
/// spitfire sets for the programs it starts (so a terminal or a shell in
/// a session always reaches that session's spitfire, nested ones
/// included), else the socket of the spitfire serving `$WAYLAND_DISPLAY`,
/// else `$XDG_RUNTIME_DIR/spitfire.sock` (a link to the main
/// session's socket), falling back to `/tmp/spitfire-$USER.sock` if
/// `XDG_RUNTIME_DIR` isn't set.
pub fn default_socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SPITFIRE_SOCKET").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    // The spitfire serving the display this client would connect to.
    if let Ok(display) = std::env::var("WAYLAND_DISPLAY") {
        let path = instance_socket_path(&display);
        if !display.is_empty() && path.exists() {
            return path;
        }
    }
    legacy_socket_path()
}

/// `$XDG_RUNTIME_DIR/spitfire.sock` (or `/tmp/spitfire-$USER.sock`).
pub fn legacy_socket_path() -> PathBuf {
    if let Some(dir) = runtime_dir() {
        return dir.join("spitfire.sock");
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "unknown".into());
    std::env::temp_dir().join(format!("spitfire-{user}.sock"))
}

/// The socket of the spitfire serving the Wayland display
/// `wayland_display`: `$XDG_RUNTIME_DIR/spitfire-wayland-1.sock`. One per
/// instance, so a nested spitfire never takes the session's.
pub fn instance_socket_path(wayland_display: &str) -> PathBuf {
    let name = format!("spitfire-{wayland_display}.sock");
    match runtime_dir() {
        Some(dir) => dir.join(name),
        None => std::env::temp_dir().join(name),
    }
}

/// Points [`legacy_socket_path`] at `instance`, for clients that don't
/// know `$SPITFIRE_SOCKET` (older spitfirectl, scripts run from elsewhere),
/// unless another spitfire is already answering there: the first instance
/// keeps it.
pub fn link_legacy_socket(instance: &Path) -> io::Result<()> {
    let legacy = legacy_socket_path();
    if legacy == instance {
        return Ok(());
    }
    if UnixStream::connect(&legacy).is_ok() {
        return Ok(());
    }
    if legacy.symlink_metadata().is_ok() {
        std::fs::remove_file(&legacy)?;
    }
    std::os::unix::fs::symlink(instance, &legacy)
}

/// Writes `msg` as one JSON line (used for both requests and responses —
/// the framing is identical on both sides of the connection).
pub fn write_message<T: serde::Serialize>(stream: &mut impl Write, msg: &T) -> io::Result<()> {
    let json = serde_json::to_string(msg)?;
    stream.write_all(json.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()
}

/// Reads one JSON line. Returns `UnexpectedEof` if the peer closed the
/// connection without sending anything.
pub fn read_message<T: serde::de::DeserializeOwned>(stream: &mut impl BufRead) -> io::Result<T> {
    let mut line = String::new();
    let n = stream.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "connection closed",
        ));
    }
    serde_json::from_str(line.trim_end()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Client side: connects to `path`, sends `request`, and waits for the one
/// response line. Used by `spitfirectl`.
pub fn send_request(path: &Path, request: &Request) -> io::Result<Response> {
    let mut stream = UnixStream::connect(path)?;
    write_message(&mut stream, request)?;
    let mut reader = BufReader::new(stream);
    read_message(&mut reader)
}

/// Server side: binds the control socket at `path`, in non-blocking mode
/// so it can be driven by an event loop (see `crates/spitfire/src/ipc.rs`).
///
/// If a socket file is already there, it's removed first — assumed to be
/// left over from a previous run that didn't shut down cleanly. This means
/// a second spitfire instance silently steals the socket from a still-running
/// first one instead of failing loudly; detecting "already running" is a
/// known v1 limitation.
pub fn bind_listener(path: &Path) -> io::Result<UnixListener> {
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn message_round_trips_through_the_line_framing() {
        let req = Request::SetLayout {
            mode: "monocle".into(),
        };
        let mut buf = Vec::new();
        write_message(&mut buf, &req).unwrap();
        assert_eq!(buf.last(), Some(&b'\n'));

        let mut reader = Cursor::new(buf);
        let read_back: Request = read_message(&mut reader).unwrap();
        assert_eq!(read_back, req);
    }

    #[test]
    fn reading_from_a_closed_stream_is_unexpected_eof() {
        let mut reader = Cursor::new(Vec::<u8>::new());
        let result: io::Result<Request> = read_message(&mut reader);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn default_socket_path_uses_xdg_runtime_dir_when_set() {
        // SAFETY: this test only runs in this process; no other thread here
        // reads/writes XDG_RUNTIME_DIR concurrently.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000") };
        unsafe { std::env::remove_var("SPITFIRE_SOCKET") };
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
        assert_eq!(
            default_socket_path(),
            PathBuf::from("/run/user/1000/spitfire.sock")
        );
        assert_eq!(
            instance_socket_path("wayland-2"),
            PathBuf::from("/run/user/1000/spitfire-wayland-2.sock")
        );
        unsafe { std::env::set_var("SPITFIRE_SOCKET", "/run/user/1000/spitfire-wayland-2.sock") };
        assert_eq!(
            default_socket_path(),
            PathBuf::from("/run/user/1000/spitfire-wayland-2.sock")
        );
        unsafe { std::env::remove_var("SPITFIRE_SOCKET") };
        unsafe { std::env::remove_var("XDG_RUNTIME_DIR") };
    }

    #[test]
    fn bind_listener_replaces_a_stale_socket_file() {
        let path = std::env::temp_dir().join(format!(
            "spitfire-ipc-test-{:?}.sock",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&path);

        let first = bind_listener(&path).unwrap();
        // Simulate a stale socket left behind by a crashed run: the file
        // exists on disk, but nothing is accepting on it anymore.
        drop(first);
        assert!(path.exists());

        let second = bind_listener(&path);
        assert!(
            second.is_ok(),
            "bind_listener should clean up a stale socket file"
        );

        let _ = std::fs::remove_file(&path);
    }
}
