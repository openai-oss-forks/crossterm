//! Cell-size replies use the same live Unix reader as keys and bracketed paste.
#![cfg(test)]

use super::tests::source_with_input;
use crate::event::{Event, InternalEvent, KeyCode, KeyEvent, KeyModifiers, source::EventSource};
use std::{io::Write, time::Duration};

fn key(c: char) -> InternalEvent {
    InternalEvent::Event(Event::Key(KeyEvent::new(
        KeyCode::Char(c),
        if c.is_ascii_uppercase() {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        },
    )))
}

#[test]
fn live_cell_size_report_survives_every_split() {
    let report = b"\x1b[6;20;10t";
    for split in 0..report.len() {
        let (mut source, mut writer) = source_with_input();
        writer.write_all(&report[..split]).unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            None
        );
        writer.write_all(&report[split..]).unwrap();
        writer.write_all(b"q").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            Some(InternalEvent::Event(Event::CellSize(10, 20))),
            "split {split}"
        );
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            Some(key('q'))
        );
    }
}

#[test]
fn live_cell_size_invalid_reports_leave_the_next_key() {
    for report in [
        b"\x1b[6;0;10t".as_slice(),
        b"\x1b[6;20;0t",
        b"\x1b[6;65536;10t",
        b"\x1b[6;;10t",
        b"\x1b[6;20;10;1t",
    ] {
        for split in 0..report.len() {
            let (mut source, mut writer) = source_with_input();
            writer.write_all(&report[..split]).unwrap();
            assert_eq!(
                source.try_read(Some(Duration::from_millis(1))).unwrap(),
                None
            );
            writer.write_all(&report[split..]).unwrap();
            writer.write_all(b"q").unwrap();
            let event = source.try_read(Some(Duration::from_millis(1))).unwrap();
            if matches!(event, Some(InternalEvent::Event(Event::CellSize(_, _)))) {
                assert_eq!(
                    source.try_read(Some(Duration::from_millis(1))).unwrap(),
                    Some(key('q'))
                );
            } else {
                assert_eq!(event, Some(key('q')), "report {report:?}, split {split}");
            }
        }
    }
}

#[test]
fn partial_cell_size_report_does_not_consume_typing_or_escape() {
    let report = b"\x1b[6;20;10t";
    for split in 3..report.len() {
        let prefix = &report[..split];
        let (mut source, mut writer) = source_with_input();
        writer.write_all(prefix).unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            None
        );
        writer.write_all(b"qAQZ\x1b").unwrap();
        for c in "qAQZ".chars() {
            assert_eq!(
                source.try_read(Some(Duration::from_millis(1))).unwrap(),
                Some(key(c))
            );
        }
        assert_eq!(
            source.try_read(Some(Duration::from_millis(100))).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
    }
}

#[cfg(feature = "bracketed-paste")]
#[test]
fn partial_cell_size_report_preserves_exact_paste_at_every_split() {
    let paste = b"\x1b[200~draft\r\n\x1b[6;20;10t\x1b[201~";
    for split in 0..paste.len() {
        let (mut source, mut writer) = source_with_input();
        writer.write_all(b"\x1b[6;20;").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            None
        );
        writer.write_all(&paste[..split]).unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            None
        );
        writer.write_all(&paste[split..]).unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            Some(InternalEvent::Event(Event::Paste(
                "draft\r\n\x1b[6;20;10t".into()
            ))),
            "split {split}"
        );
    }
}

#[cfg(feature = "event-stream")]
mod queries {
    use std::time::Instant;

    use super::*;

    fn after_escape() -> super::super::Parser {
        let mut parser = super::super::Parser::default();
        assert!(parser.expect_cell_size_reply());
        parser.buffer_external_input(b"\x1b");
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(parser.finish_pending_escape(), None);
        parser
    }

    #[test]
    fn a_requested_report_can_outlast_the_keyboard_deadline() {
        let mut parser = after_escape();
        for byte in b"[6;20;10t" {
            parser.buffer_external_input(std::slice::from_ref(byte));
        }
        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::CellSize(10, 20)))
        );
        // A successful reply releases the next Escape on its ordinary timer.
        parser.buffer_external_input(b"\x1b");
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(
            parser.finish_pending_escape(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
    }

    #[test]
    fn late_typing_that_does_not_form_a_cell_report_releases_the_original_key() {
        for suffix in ["a", "[A", "[6;5~", "[6;20R", "]10;hello", "]52;abc"] {
            let mut parser = after_escape();
            parser.buffer_external_input(suffix.as_bytes());
            assert_eq!(
                parser.next(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
            );
            assert_eq!(
                parser.collect::<Vec<_>>(),
                suffix.chars().map(key).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn overlapping_color_and_cell_queries_can_each_claim_their_prefix() {
        let (mut source, _writer) = source_with_input();
        source.expect_startup_color_replies(
            crate::event::PendingColorReplies {
                foreground: false,
                background: true,
            },
            Duration::from_secs(1),
        );
        assert!(source.prepare_cell_size_query());
        let parser = &mut source.parser;
        for tail in [b"]11;rgb:a/b/c\x07".as_slice(), b"[6;20;10t"] {
            parser.buffer_external_input(b"\x1b");
            parser.pending_escape_deadline = Some(Instant::now());
            assert_eq!(parser.finish_pending_escape(), None);
            parser.buffer_external_input(tail);
            if tail[0] == b']' {
                assert!(matches!(
                    parser.next(),
                    Some(InternalEvent::OscColor { slot: 11, .. })
                ));
            } else {
                assert_eq!(
                    parser.next(),
                    Some(InternalEvent::Event(Event::CellSize(10, 20)))
                );
            }
        }
    }

    #[test]
    fn an_unanswered_query_keeps_escape_responsive() {
        let (mut source, mut writer) = source_with_input();
        assert!(source.prepare_cell_size_query());
        writer.write_all(b"\x1b").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(250))).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
    }

    #[test]
    fn a_queued_reply_survives_discard_and_releases_the_escape_window() {
        let mut parser = after_escape();
        parser.buffer_external_input(b"[6;20;10t");
        parser.discard_buffered_input();
        parser.buffer_external_input(b"\x1b");
        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::CellSize(10, 20)))
        );
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(
            parser.finish_pending_escape(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
    }

    #[test]
    fn query_waits_for_unread_input_and_an_old_queued_report() {
        let (mut source, mut writer) = source_with_input();
        writer.write_all(b"x\x1b[6;20;10t").unwrap();
        assert!(!source.prepare_cell_size_query());
        let timeout = Some(Duration::from_millis(100));
        assert_eq!(source.try_read(timeout).unwrap(), Some(key('x')));
        assert!(!source.prepare_cell_size_query());
        assert_eq!(
            source.try_read(timeout).unwrap(),
            Some(InternalEvent::Event(Event::CellSize(10, 20)))
        );
        assert!(source.prepare_cell_size_query());
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn query_waits_for_the_paste_boundary() {
        let (mut source, mut writer) = source_with_input();
        source.buffer_input(b"\x1b[200~left", &mut Default::default());
        assert!(!source.prepare_cell_size_query());
        writer.write_all(b"right\x1b[201~").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(100))).unwrap(),
            Some(InternalEvent::Event(Event::Paste("leftright".into())))
        );
        assert!(source.prepare_cell_size_query());
    }
}

#[test]
fn cell_size_handling_preserves_short_modified_keys() {
    let (mut source, mut writer) = source_with_input();
    writer.write_all(b"\x1b[6").unwrap();
    assert_eq!(
        source.try_read(Some(Duration::from_millis(1))).unwrap(),
        None
    );
    writer.write_all(b"A\x1b[1;6A\x1b[6P\x1b[6;20A").unwrap();
    for code in [KeyCode::Up, KeyCode::Up, KeyCode::F(1)] {
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                code,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ))))
        );
    }
    // After the first semicolon, A interrupts a truncated report.
    assert_eq!(
        source.try_read(Some(Duration::from_millis(1))).unwrap(),
        Some(key('A'))
    );
}

#[test]
fn cell_size_handling_preserves_escape_and_modified_page_down() {
    let (mut source, mut writer) = source_with_input();
    writer.write_all(b"\x1b\x1b[6;20;10t\x1b[6;5~").unwrap();
    for expected in [
        InternalEvent::Event(Event::Key(KeyCode::Esc.into())),
        InternalEvent::Event(Event::CellSize(10, 20)),
        InternalEvent::Event(Event::Key(KeyEvent::new(
            KeyCode::PageDown,
            KeyModifiers::CONTROL,
        ))),
    ] {
        assert_eq!(
            source.try_read(Some(Duration::from_millis(1))).unwrap(),
            Some(expected)
        );
    }
}
