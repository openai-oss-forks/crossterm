//! Exercise the public input handoff with a real controlling terminal.
#![cfg(all(
    unix,
    feature = "event-stream",
    feature = "libc",
    feature = "bracketed-paste"
))]

use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crossterm::event::{self, ColorReportHandoff, Event, KeyCode};

#[test]
fn acknowledgement_and_paste_wait_for_completion() {
    let mut terminal = Terminal::start("complete");
    terminal.wait_for(b"\x1b[c");
    terminal.write(b"\x1b[?1;2c\x1b[200~first-");
    terminal.pump(Duration::from_millis(80));
    assert!(!terminal.output.windows(12).any(|s| s == b"HANDOFF_DONE"));
    terminal.write(b"last\x1b[201~x");
    terminal.wait_for(b"HANDOFF_SUCCESS");
    assert!(terminal.child.wait().unwrap().success());
}

#[test]
fn complete_input_after_the_acknowledgement_is_available_without_polling() {
    let mut terminal = Terminal::start("same-read");
    terminal.wait_for(b"\x1b[c");
    terminal.write(b"\x1b[?1;2c\x1b[200~first-last\x1b[201~x");
    terminal.wait_for(b"HANDOFF_SUCCESS");
    assert!(terminal.child.wait().unwrap().success());
}

#[test]
fn acknowledgement_and_partial_paste_timeout_can_resume() {
    let mut terminal = Terminal::start("timeout");
    terminal.wait_for(b"\x1b[c");
    terminal.write(b"\x1b[?1;2c\x1b[200~first-");
    terminal.wait_for(b"HANDOFF_TIMEOUT");
    terminal.write(b"last\x1b[201~x");
    terminal.wait_for(b"\x1b[?30000$p");
    // The first acknowledgement cannot complete this retry.
    terminal.write(b"\x1b[?1;2c");
    terminal.pump(Duration::from_millis(40));
    assert!(!terminal.output.windows(12).any(|s| s == b"HANDOFF_DONE"));
    terminal.write(b"\x1b[?30000;0$y");
    terminal.wait_for(b"HANDOFF_SUCCESS");
    assert!(terminal.child.wait().unwrap().success());
}

#[test]
fn acknowledgement_releases_the_query_deadline_for_literal_escape() {
    for (case, key) in [
        ("query-escape", b"\x1b".as_slice()),
        ("query-alt", b"\x1b]"),
    ] {
        let mut terminal = Terminal::start(case);
        terminal.wait_for(b"\x1b[c");
        let mut response = b"\x1b[?1;2c".to_vec();
        response.extend_from_slice(key);
        terminal.write(&response);
        terminal.wait_for(b"HANDOFF_DONE");
        terminal.write(b"x");
        terminal.wait_for(b"HANDOFF_SUCCESS");
        assert!(terminal.child.wait().unwrap().success());
    }
}

#[test]
#[ignore = "child process for the controlling-terminal tests"]
fn handoff_child() {
    let case = std::env::var("CROSSTERM_HANDOFF_TEST").unwrap();
    crossterm::terminal::enable_raw_mode().unwrap();
    if case.starts_with("query-") {
        event::buffer_input_with_pending_color_replies(
            b"",
            event::PendingColorReplies {
                foreground: true,
                background: true,
            },
            Duration::from_secs(2),
        )
        .unwrap();
        let stream = crossterm::event::TerminalEventStream::default();
        assert!(stream.prepare_color_query());
        drop(stream);
    }
    let mut handoff = ColorReportHandoff::default();
    if case == "timeout" {
        assert!(!handoff.drain(Duration::from_millis(120)).unwrap());
        println!("HANDOFF_TIMEOUT");
    }
    let timeout = if case.starts_with("query-") {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(2)
    };
    assert!(handoff.drain(timeout).unwrap());
    println!("HANDOFF_DONE");
    let expected = match case.as_str() {
        "query-escape" => Event::Key(KeyCode::Esc.into()),
        "query-alt" => Event::Key(event::KeyEvent::new(
            KeyCode::Char(']'),
            event::KeyModifiers::ALT,
        )),
        _ => Event::Paste("first-last".into()),
    };
    let read = || match case.as_str() {
        "complete" | "same-read" => {
            event::try_read().expect("decoded input must be queued at handoff")
        }
        _ => event::read().unwrap(),
    };
    assert_eq!(read(), expected);
    assert_eq!(read(), Event::Key(KeyCode::Char('x').into()));
    assert!(!event::poll(Duration::ZERO).unwrap());
    crossterm::terminal::disable_raw_mode().unwrap();
    println!("HANDOFF_SUCCESS");
}

struct Terminal {
    master: File,
    child: Child,
    output: Vec<u8>,
}

impl Terminal {
    fn start(case: &str) -> Self {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty initializes both descriptors; optional arguments are null.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        // SAFETY: openpty returned two unique owned descriptors.
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "handoff_child", "--ignored", "--nocapture"])
            .env("CROSSTERM_HANDOFF_TEST", case)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: the child only invokes async-signal-safe syscalls before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self {
            master,
            child: command.spawn().unwrap(),
            output: Vec::new(),
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
        self.master.flush().unwrap();
    }

    fn pump(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            let mut fd = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: fd is one initialized poll descriptor for an open PTY.
            if unsafe { libc::poll(&mut fd, 1, 5) } > 0 {
                let mut buffer = [0; 4096];
                match self.master.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => self.output.extend_from_slice(&buffer[..count]),
                }
            }
        }
    }

    fn wait_for(&mut self, bytes: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.output.windows(bytes.len()).any(|s| s == bytes) {
            self.pump(Duration::from_millis(10));
            assert!(
                Instant::now() < deadline,
                "missing {:?}: {}",
                bytes,
                String::from_utf8_lossy(&self.output)
            );
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
