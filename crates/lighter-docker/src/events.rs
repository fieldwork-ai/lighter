//! Following what Docker says has changed.
//!
//! Docker is asked for the events that matter and sends no others, so one
//! arriving is all there is to know: nothing here reads what an event says.
//! Its fields are not the same in every engine (API 1.52 dropped `status`,
//! and a request that names no version gets the newest the engine has), and a
//! watcher that looked for one that had gone heard nothing, for as long as
//! the machine ran.

use std::path::Path;
use std::time::Duration;

use crate::http;

/// How long to leave a daemon that has gone before asking it again.
const RECONNECT: Duration = Duration::from_millis(500);

/// Calls `changed` now, on every event of one of `types` whose action is one
/// of `actions`, and after each reconnection, until `stop` is asked.
///
/// Now, and again after a gap, because what happened while nobody was
/// listening is not told later. And in this thread, from inside the stream: a
/// healthy stream never returns, so a flag acted on after it did would only
/// be acted on when Docker went away.
pub(crate) fn follow(
    socket: &Path,
    stop: &http::Stop,
    types: &[&str],
    actions: &[&str],
    changed: impl Fn(),
) {
    let path = path(types, actions);
    loop {
        changed();
        if let Err(e) = http::stream_json(socket, &path, Some(stop), |_| changed()) {
            tracing::debug!(%e, "docker event stream ended");
        }
        if stop.asked() {
            return;
        }
        // The daemon restarted, or the guest is not up yet.
        std::thread::sleep(RECONNECT);
    }
}

/// The request for those events. The filters are a JSON document in a query
/// parameter.
fn path(types: &[&str], actions: &[&str]) -> String {
    let filters = serde_json::json!({ "type": types, "event": actions }).to_string();
    let mut path = String::from("/events?filters=");
    for byte in filters.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            path.push(byte as char);
        } else {
            path.push_str(&format!("%{byte:02X}"));
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc::channel;

    #[test]
    fn the_filters_are_a_json_document_in_the_query() {
        assert_eq!(
            path(&["container"], &["start", "die"]),
            "/events?filters=%7B%22event%22%3A%5B%22start%22%2C%22die%22%5D%2C\
             %22type%22%3A%5B%22container%22%5D%7D"
        );
    }

    /// Whatever an event says of itself: as Engine 28 sends it, as Engine 29
    /// does, and as one yet to come might.
    #[test]
    fn every_event_docker_sends_is_a_change() {
        let socket = std::env::temp_dir().join(format!("lighter-events-{}", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let (send, events) = channel::<&str>();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let mut stream = reader.into_inner();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            for event in events {
                write!(stream, "{:x}\r\n{event}\n\r\n", event.len() + 1).unwrap();
            }
        });
        let stop = http::Stop::new();
        let (tell, told) = channel();
        let (path, handle) = (socket.clone(), std::sync::Arc::clone(&stop));
        let following = std::thread::spawn(move || {
            follow(&path, &handle, &["container"], &["start"], || {
                tell.send(()).unwrap()
            })
        });
        let wait = || {
            told.recv_timeout(Duration::from_secs(5))
                .expect("a change to be told")
        };
        wait();
        for event in [
            r#"{"status":"start","id":"a","Type":"container","Action":"start"}"#,
            r#"{"Type":"container","Action":"start"}"#,
            "{}",
        ] {
            assert!(told.try_recv().is_err());
            send.send(event).unwrap();
            wait();
        }
        stop.stop();
        following.join().unwrap();
        let _ = std::fs::remove_file(&socket);
    }
}
