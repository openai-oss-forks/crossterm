#![cfg(all(windows, feature = "events", feature = "bracketed-paste"))]

use std::fs::{File, OpenOptions};
use std::os::windows::{io::AsRawHandle, process::CommandExt};
use std::process::Command;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers, Win32InputMode};
use winapi::um::consoleapi::{GetConsoleMode, GetNumberOfConsoleInputEvents, SetConsoleMode};
use winapi::um::winbase::CREATE_NEW_CONSOLE;
use winapi::um::wincon::{
    ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_VIRTUAL_TERMINAL_INPUT,
    INPUT_RECORD, KEY_EVENT, WriteConsoleInputW,
};

const CHILD: &str = "CROSSTERM_HANDOFF_TEST_CHILD";

fn console(test: &str) -> Option<File> {
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, "1")
            .creation_flags(CREATE_NEW_CONSOLE)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return None;
    }
    Some(
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .unwrap(),
    )
}

fn read_event() -> Event {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero() && event::poll(left).unwrap(),
            "missing expected event"
        );
        match event::read().unwrap() {
            Event::FocusGained | Event::FocusLost | Event::Resize(_, _) => continue,
            event => return event,
        }
    }
}

fn buffer_without_key() {
    while event::poll(Duration::ZERO).unwrap() {
        assert!(matches!(
            event::read().unwrap(),
            Event::FocusGained | Event::FocusLost | Event::Resize(_, _)
        ));
    }
}

fn inject(input: &File, units: &[u16]) {
    let records: Vec<_> = units
        .iter()
        .map(|&unit| {
            let mut record = INPUT_RECORD {
                EventType: KEY_EVENT,
                ..INPUT_RECORD::default()
            };
            // SAFETY: this is a KEY_EVENT record, and its union storage is initialized.
            unsafe {
                let key = record.Event.KeyEvent_mut();
                key.bKeyDown = 1;
                key.wRepeatCount = 1;
                *key.uChar.UnicodeChar_mut() = unit;
            }
            record
        })
        .collect();
    let mut written = 0;
    // SAFETY: input is a live console handle; records and written point to valid storage.
    assert_ne!(
        unsafe {
            WriteConsoleInputW(
                input.as_raw_handle() as _,
                records.as_ptr(),
                records.len() as u32,
                &mut written,
            )
        },
        0
    );
    assert_eq!(written as usize, records.len());
}

fn inject_text(input: &File, text: &str) {
    inject(input, &text.encode_utf16().collect::<Vec<_>>());
}

fn prepare(input: &File) {
    inject_text(input, "\x1b[?2004;1$y\x1b[?9001;2$y");
    assert_eq!(
        event::prepare_windows_framed_paste(Duration::from_millis(250)).unwrap(),
        Some(Win32InputMode::Disabled)
    );
    let mut mode = 0;
    // SAFETY: this isolated child owns the console and mode is writable.
    assert_ne!(
        unsafe { GetConsoleMode(input.as_raw_handle() as _, &mut mode) },
        0
    );
    mode = (mode | ENABLE_VIRTUAL_TERMINAL_INPUT)
        & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
    // SAFETY: the console handle and mode are valid.
    assert_ne!(
        unsafe { SetConsoleMode(input.as_raw_handle() as _, mode) },
        0
    );
}

fn begin_paste(input: &File) {
    // A single native batch puts Ctrl+G before the incomplete paste.
    inject_text(input, "\x07\x1b[200~first\n\t\x07");
    assert_eq!(
        read_event(),
        Event::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
    );
    let mut count = 0;
    // SAFETY: input is live and count is writable.
    assert_ne!(
        unsafe { GetNumberOfConsoleInputEvents(input.as_raw_handle() as _, &mut count) },
        0
    );
    assert_eq!(
        count, 0,
        "partial paste must already be owned by the parser"
    );
}

fn assert_paste() {
    assert_eq!(read_event(), Event::Paste("first\n\t\x07last".into()));
    assert_eq!(
        read_event(),
        Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
    );
}

#[test]
#[serial_test::serial]
fn delayed_paste_stays_with_original_reader() {
    let Some(input) = console("delayed_paste_stays_with_original_reader") else {
        return;
    };
    prepare(&input);
    begin_paste(&input);
    let writer = input.try_clone().unwrap();
    let start = Instant::now();
    let tail = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        inject_text(&writer, "last\x1b[201~x");
    });
    assert!(event::prepare_windows_input_handoff(Duration::from_millis(500)).unwrap());
    assert!(
        start.elapsed() >= Duration::from_millis(60),
        "handoff returned before the paste tail"
    );
    tail.join().unwrap();
    assert_paste();
}

#[test]
#[serial_test::serial]
fn startup_waits_for_the_reader_to_deliver_paste_and_following_keys() {
    let Some(input) = console("startup_waits_for_the_reader_to_deliver_paste_and_following_keys")
    else {
        return;
    };
    prepare(&input);
    begin_paste(&input);
    let ready = || event::try_prepare_windows_startup_handoff(Duration::from_millis(10)).unwrap();
    assert!(!ready());
    inject_text(&input, "last\x1b[201~x");
    assert!(!ready());
    let mut unread = 0;
    // SAFETY: input owns a console handle and unread points to writable storage.
    assert_ne!(
        unsafe { GetNumberOfConsoleInputEvents(input.as_raw_handle() as _, &mut unread) },
        0
    );
    assert!(
        unread > 0,
        "startup must leave native records with the reader"
    );
    assert!(event::poll(Duration::from_millis(250)).unwrap());
    assert!(!ready(), "poll queued a paste for the current reader");
    assert_eq!(read_event(), Event::Paste("first\n\t\x07last".into()));
    assert!(!ready(), "the source still holds the next key");
    assert_eq!(
        read_event(),
        Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
    );
    buffer_without_key();
    assert!(ready());
}

#[test]
#[serial_test::serial]
fn startup_keeps_an_escape_decoded_by_the_boundary_check() {
    let Some(input) = console("startup_keeps_an_escape_decoded_by_the_boundary_check") else {
        return;
    };
    prepare(&input);
    inject_text(&input, "\x1b");
    buffer_without_key();
    std::thread::sleep(Duration::from_millis(40));
    assert!(!event::try_prepare_windows_startup_handoff(Duration::ZERO).unwrap());
    assert_eq!(
        read_event(),
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    );
    buffer_without_key();
    assert!(event::try_prepare_windows_startup_handoff(Duration::ZERO).unwrap());
}

#[test]
#[serial_test::serial]
fn timeout_retains_paste_for_retry() {
    let Some(input) = console("timeout_retains_paste_for_retry") else {
        return;
    };
    prepare(&input);
    begin_paste(&input);
    assert!(!event::prepare_windows_input_handoff(Duration::from_millis(40)).unwrap());
    inject_text(&input, "last\x1b[201~x");
    assert!(event::prepare_windows_input_handoff(Duration::from_millis(250)).unwrap());
    assert_paste();
}

#[test]
#[serial_test::serial]
fn escape_and_surrogate_boundaries_are_preserved() {
    let Some(input) = console("escape_and_surrogate_boundaries_are_preserved") else {
        return;
    };
    prepare(&input);
    inject_text(&input, "\x1b");
    assert!(event::prepare_windows_input_handoff(Duration::from_millis(250)).unwrap());
    assert_eq!(
        read_event(),
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
    );
    // Carry UTF-16 halves inside Win32 reports so the console host cannot normalize them.
    // VK=0 exercises the VT decoder; VK_PACKET exercises the native surrogate buffer.
    for vk in [0, 231] {
        inject_text(&input, &format!("\x1b[{vk};0;55357;1;0;1_"));
        assert!(!event::prepare_windows_input_handoff(Duration::from_millis(40)).unwrap());
        assert!(!event::try_prepare_windows_startup_handoff(Duration::ZERO).unwrap());
        inject_text(&input, &format!("\x1b[{vk};0;56898;1;0;1_"));
        assert!(event::prepare_windows_input_handoff(Duration::from_millis(250)).unwrap());
        assert_eq!(
            read_event(),
            Event::Key(KeyEvent::new(KeyCode::Char('🙂'), KeyModifiers::NONE))
        );
    }
}

#[test]
#[serial_test::serial]
fn queued_escape_continuation_precedes_expiry() {
    let Some(input) = console("queued_escape_continuation_precedes_expiry") else {
        return;
    };
    prepare(&input);
    inject_text(&input, "\x1b");
    buffer_without_key();
    std::thread::sleep(Duration::from_millis(40));
    inject_text(&input, "[200~kept\x1b[201~x");
    assert!(!event::try_prepare_windows_startup_handoff(Duration::ZERO).unwrap());
    assert!(event::prepare_windows_input_handoff(Duration::from_millis(250)).unwrap());
    assert_eq!(read_event(), Event::Paste("kept".into()));
    assert_eq!(
        read_event(),
        Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
    );
}
