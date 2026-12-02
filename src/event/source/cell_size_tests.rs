//! Cell-size replies use the same live Unix reader as keys and bracketed paste.
#![cfg(test)]

use super::tests::source_with_input;
use crate::event::{
    Event, InputDiscardStatus, InternalEvent, KeyCode, KeyEvent, KeyModifiers, source::EventSource,
};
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
fn cell_size_report_survives_a_discard_at_every_split() {
    for (report, width, height) in [
        (b"\x1b[6;20;10t".as_slice(), 10, 20),
        (b"\x1b[6;65535;65534t", 65534, 65535),
        (b"\x1b[6;0;0t", 0, 0),
    ] {
        for split in 1..report.len() {
            let (mut source, mut writer) = source_with_input();
            source.buffer_input(&report[..split], &mut Default::default());
            assert_ne!(
                source.discard_buffered_input(),
                InputDiscardStatus::Complete
            );
            writer.write_all(&report[split..]).unwrap();
            writer.write_all(b"q").unwrap();
            let timeout = Some(Duration::from_millis(100));
            assert_eq!(
                source.try_read(timeout).unwrap(),
                Some(InternalEvent::Event(Event::CellSize(width, height))),
                "split {split}"
            );
            assert_eq!(source.try_read(timeout).unwrap(), Some(key('q')));
            assert_eq!(
                source.discard_buffered_input(),
                InputDiscardStatus::Complete
            );
        }
    }
}

#[test]
fn repeated_discards_preserve_one_report_and_quarantine_stale_keys() {
    let mut parser = super::Parser::default();
    parser.advance(b"old\x1b[6;20;", true);
    for byte in b"10t" {
        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::ControlSequenceInProgress
        );
        parser.advance(std::slice::from_ref(byte), true);
    }
    parser.advance(b"stale", true);
    assert_eq!(
        parser.discard_buffered_input(),
        InputDiscardStatus::Complete
    );
    parser.advance(b"q", true);
    assert_eq!(
        parser.collect::<Vec<_>>(),
        [InternalEvent::Event(Event::CellSize(10, 20)), key('q')]
    );
}

#[test]
fn discarded_cell_prefix_keeps_keys_and_other_frames_quarantined() {
    for suffix in [
        b"A".as_slice(),
        b";5~",
        b";10R",
        b";3u",
        b";20;\rt",
        b";65536;10t",
        b";20;10;2t",
        b";20;\x1b[200~\x1b[6;20;10t\r\x1b[201~",
        b";20;\x1b]52;c;\x1b[6;20;10t\x07",
    ] {
        let mut parser = super::Parser::default();
        parser.advance(b"\x1b[6", true);
        for byte in suffix {
            assert_ne!(
                parser.discard_buffered_input(),
                InputDiscardStatus::Complete
            );
            parser.advance(std::slice::from_ref(byte), true);
            assert_eq!(parser.next(), None, "suffix {suffix:?}");
        }
        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::Complete
        );
        parser.advance(b"q", true);
        assert_eq!(parser.collect::<Vec<_>>(), [key('q')]);
    }
}

#[test]
fn discarded_cell_prefix_can_be_interrupted_by_a_fresh_report() {
    let mut parser = super::Parser::default();
    parser.advance(b"\x1b[6;20;", true);
    parser.discard_buffered_input();
    parser.advance(b"\x1b[6;24;12tq", true);
    assert_eq!(
        parser.collect::<Vec<_>>(),
        [InternalEvent::Event(Event::CellSize(12, 24)), key('q')]
    );
}

#[test]
fn overlong_discarded_cell_prefix_stays_bounded_until_its_final_byte() {
    let mut parser = super::Parser::default();
    parser.advance(b"\x1b[6;", true);
    parser.discard_buffered_input();
    for _ in 0..4096 {
        parser.advance(b"0", true);
        assert!(parser.buffer.len() <= 64);
    }
    parser.advance(b"20;10tq", true);
    assert_eq!(parser.collect::<Vec<_>>(), [key('q')]);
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
