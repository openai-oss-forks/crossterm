use std::io::Write;

use crate::event::{PendingColorReplies, source::EventSource};

use super::*;

const BOTH: PendingColorReplies = PendingColorReplies {
    foreground: true,
    background: true,
};

const BACKGROUND: PendingColorReplies = PendingColorReplies {
    foreground: false,
    background: true,
};

fn replay(input: &[u8], pending: PendingColorReplies) -> Parser {
    let mut parser = Parser {
        startup_colors: StartupColors::new(pending, OSC_REPLY_TIMEOUT),
        ..Parser::default()
    };
    parser.buffer_startup_input(input);
    parser
}

fn paste(text: &str) -> InternalEvent {
    InternalEvent::Event(Event::Paste(text.to_owned()))
}

#[test]
fn completing_a_startup_reply_inside_a_paste_releases_escape() {
    let (mut source, mut writer) = super::super::tests::source_with_input();
    let mut events = Default::default();
    source.buffer_input_with_pending_color_replies(
        b"\x1b[200~left\x1b]11;rgb:",
        BACKGROUND,
        OSC_REPLY_TIMEOUT,
        &mut events,
    );
    assert!(events.is_empty());
    writer
        .write_all(b"aaaa/bbbb/cccc\x07right\x1b[201~\x1b")
        .unwrap();
    let timeout = Some(Duration::from_millis(250));
    assert_eq!(source.try_read(timeout).unwrap(), Some(paste("leftright")));
    assert_eq!(
        source.try_read(timeout).unwrap(),
        Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
    );
}

#[test]
fn every_split_preserves_pasted_utf8_and_retires_only_the_matching_slot() {
    for (reply, foreground) in [
        ("\x1b]10;rgb:ffff/0/22\x07", true),
        ("\x1b]11;RGBA:aa/bb/ccc/f\x1b\\", false),
    ] {
        for boundary in 1..reply.len() {
            let mut input = b"\x1b[200~\xc3".to_vec();
            input.extend_from_slice(&reply.as_bytes()[..boundary]);
            let mut parser = replay(&input, BOTH);
            for byte in &reply.as_bytes()[boundary..] {
                parser.buffer_external_input(std::slice::from_ref(byte));
            }
            assert_eq!(parser.startup_colors.pending.foreground, !foreground);
            assert_eq!(parser.startup_colors.pending.background, foreground);
            // The reply finished within its budget. The user may paste for longer.
            parser.startup_colors.deadline = Some(Instant::now());
            parser.buffer_external_input(b"\xa9\x1b[201~");
            assert_eq!(parser.collect::<Vec<_>>(), [paste("é")], "{boundary}");
        }
    }
}

#[test]
fn unrelated_paste_contents_stay_literal_and_leave_the_reply_pending() {
    for (before, after) in [
        ("", "\x1b]11;rgb:a/b/c\x07"),
        ("\x1b]11;rgb:a/b/c\x07", "\x07"),
        ("\x1b]10;rgb:", "a/b/c\x07"),
        ("\x1b]52;c;", "a/b/c\x1b\\"),
        ("\x1b]11;rgb:", "a/b\x07"),
        ("\x1b]11;rgba:a/b/c/", "z\x07"),
        ("\x1b]11;rgb:", "a/b/c"),
        ("\x1b]11;", "x\x1b]11;rgb:a/b/c\x07"),
    ] {
        let mut parser = replay(format!("\x1b[200~{before}").as_bytes(), BACKGROUND);
        parser.buffer_external_input(format!("{after}\x1b[201~").as_bytes());
        assert!(parser.startup_colors.pending.background);
        assert_eq!(
            parser.collect::<Vec<_>>(),
            [paste(&format!("{before}{after}"))]
        );
    }
}

#[test]
fn an_expired_reply_is_literal() {
    let mut parser = replay(b"\x1b[200~\x1b]11;rgb:", BACKGROUND);
    parser.startup_colors.deadline = Some(Instant::now());
    parser.buffer_external_input(b"a/b/c\x07\x1b[201~");
    assert_eq!(parser.collect::<Vec<_>>(), [paste("\x1b]11;rgb:a/b/c\x07")]);
}

#[test]
fn a_split_reply_can_be_followed_immediately_by_the_other_requested_color() {
    for (gap, expected_extra) in [("", ""), ("!", "!\x1b]11;rgb:d/e/f\x1b\\")] {
        let mut parser = replay(b"\x1b[200~left\x1b]10;rgb:", BOTH);
        let tail = format!("a/b/c\x07{gap}\x1b]11;rgb:d/e/f\x1b\\right\x1b[201~");
        for byte in tail.as_bytes() {
            parser.buffer_external_input(std::slice::from_ref(byte));
        }
        assert!(!parser.startup_colors.pending.foreground);
        assert_eq!(parser.startup_colors.pending.background, !gap.is_empty());
        assert_eq!(
            parser.collect::<Vec<_>>(),
            [paste(&format!("left{expected_extra}right"))]
        );
    }
}

#[test]
fn reply_size_limit_includes_the_terminator() {
    let prefix = "\x1b]11;rgb:a/b/c";
    for size in [1024, 1025] {
        for terminator in ["\x07", "\x1b\\"] {
            let mut parser = replay(format!("\x1b[200~{prefix}").as_bytes(), BACKGROUND);
            let padding = " ".repeat(size - prefix.len() - terminator.len());
            parser.buffer_external_input(format!("{padding}{terminator}\x1b[201~").as_bytes());
            let literal = format!("{prefix}{padding}{terminator}");
            assert_eq!(parser.startup_colors.pending.background, size > 1024);
            assert_eq!(
                parser.collect::<Vec<_>>(),
                [paste(if size == 1024 { "" } else { &literal })]
            );
        }
    }
}

#[test]
fn replay_does_not_claim_a_prefix_buffered_before_the_probe() {
    let prefix = b"\x1b[200~\x1b]11;rgb:";
    for cut in [prefix.len(), prefix.len() - 1] {
        let mut parser = Parser::default();
        parser.buffer_external_input(&prefix[..cut]);
        parser.startup_colors = StartupColors::new(BACKGROUND, OSC_REPLY_TIMEOUT);
        parser.buffer_startup_input(&prefix[cut..]);
        parser.buffer_external_input(b"a/b/c\x07\x1b[201~");
        assert!(parser.startup_colors.pending.background);
        assert_eq!(parser.collect::<Vec<_>>(), [paste("\x1b]11;rgb:a/b/c\x07")]);
    }
}

#[test]
fn a_second_probe_cannot_claim_the_first_probes_prefix() {
    let mut parser = replay(b"\x1b[200~\x1b]11;rgb:", BACKGROUND);
    parser.startup_colors = StartupColors::new(BACKGROUND, OSC_REPLY_TIMEOUT);
    parser.buffer_startup_input(b"a/b/c\x07");
    parser.buffer_external_input(b"\x1b[201~");
    assert!(parser.startup_colors.pending.background);
    assert_eq!(parser.collect::<Vec<_>>(), [paste("\x1b]11;rgb:a/b/c\x07")]);
}

#[test]
fn a_second_probe_preserves_already_consumed_replies() {
    let mut parser = replay(b"\x1b[200~left\x1b]10;rgb:", BOTH);
    parser.buffer_external_input(b"a/b/c\x07");
    parser.startup_colors = StartupColors::new(BACKGROUND, OSC_REPLY_TIMEOUT);
    parser.buffer_startup_input(b"\x1b]11;rgb:d/e/f\x07middle\x1b]11;rgb:");
    assert!(parser.startup_colors.pending.background);
    parser.buffer_external_input(b"1/2/3\x07right\x1b[201~");
    assert!(!parser.startup_colors.pending.background);
    assert_eq!(
        parser.collect::<Vec<_>>(),
        [paste("left\x1b]11;rgb:d/e/f\x07middleright")]
    );
}

#[test]
fn removing_a_reply_never_creates_an_early_paste_delimiter() {
    let mut parser = replay(b"\x1b[200~\x1b[20\x1b]11;rgb:", BOTH);
    parser.buffer_external_input(b"a/b/c\x071~\r\x1b[201~\x1b[200~\x1b]10;rgb:a/b/c\x07\x1b[201~");
    assert!(parser.startup_colors.pending.foreground);
    assert_eq!(
        parser.collect::<Vec<_>>(),
        [paste("\x1b[201~\r"), paste("\x1b]10;rgb:a/b/c\x07")]
    );
}

#[test]
fn a_reply_can_finish_while_the_rest_of_the_paste_is_discarded() {
    let (mut source, mut writer) = super::super::tests::source_with_input();
    source.buffer_input_with_pending_color_replies(
        b"\x1b[200~left\x1b]11;rgb:",
        BACKGROUND,
        OSC_REPLY_TIMEOUT,
        &mut Default::default(),
    );
    source.discard_buffered_input();
    source.parser.buffer_external_input(b"a/b");
    source.discard_buffered_input();
    writer.write_all(b"/c\x07ignored\r\x1b[201~\x1b").unwrap();
    assert_eq!(
        source.try_read(Some(Duration::from_millis(250))).unwrap(),
        Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
    );
}

#[test]
fn a_new_probe_can_track_a_reply_in_an_already_discarded_paste() {
    let mut parser = Parser::default();
    parser.buffer_external_input(b"\x1b[200~old");
    parser.discard_buffered_input();
    parser.startup_colors = StartupColors::new(BACKGROUND, OSC_REPLY_TIMEOUT);
    parser.buffer_startup_input(b"ignored\x1b]11;rgb:");
    parser.buffer_external_input(b"a/b/c\x07ignored\x1b[201~");
    assert!(!parser.startup_colors.pending.background);
    assert_eq!(parser.next(), None);
}

#[test]
fn discarding_an_open_paste_forgets_its_reply_range() {
    let mut parser = replay(b"\x1b[200~\x1b]11;rgb:", BOTH);
    parser.buffer_external_input(b"a/b/c\x07");
    parser.discard_buffered_input();
    parser.buffer_external_input(b"abandoned\x1b[201~\x1b[200~ok\x1b[201~");
    assert_eq!(parser.collect::<Vec<_>>(), [paste("ok")]);
}
