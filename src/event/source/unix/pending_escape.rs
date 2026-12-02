//! A legacy Alt+] key and an OSC reply both begin with ESC ]. Use the Escape
//! ambiguity window until a numeric selector and semicolon identify a reply.
//! Replayed partial OSC 10/11 selectors get the reply budget across the
//! startup-reader handoff. After the keyboard deadline, an outstanding
//! startup register report can also claim its CSI prefix.
//! Completed replies (including unsupported ones) still take the normal path.

use std::time::{Duration, Instant};

use crate::event::{Event, InternalEvent, KeyCode, KeyEvent, KeyModifiers};

use super::Parser;

const ESCAPE_TIMEOUT: Duration = Duration::from_millis(20);
// Match the foreground/background color query budget after the OSC header.
const OSC_REPLY_TIMEOUT: Duration = Duration::from_secs(2);
const REGISTER_ITEM: &[u8] = b"\x1b[?1;";
const MAX_REGISTER_DIGITS: usize = 10;

#[derive(Debug, Default)]
pub(super) struct StartupColorRegisters {
    deadline: Option<Instant>,
    held_escape: Option<RegisterEscape>,
}

#[derive(Debug, Clone, Copy)]
enum RegisterEscape {
    Registers,
    RegistersOrColor,
}

fn continues_register_reply(input: &[u8], byte: u8) -> bool {
    if REGISTER_ITEM.starts_with(input) && input.len() < REGISTER_ITEM.len() {
        return REGISTER_ITEM[input.len()] == byte;
    }
    match input.strip_prefix(REGISTER_ITEM) {
        Some([]) => matches!(byte, b'0'..=b'3'),
        Some([b'0'..=b'3']) => byte == b';',
        Some([b'1'..=b'3', b';', value @ ..]) => {
            value.len() < MAX_REGISTER_DIGITS && byte.is_ascii_digit()
        }
        _ => false,
    }
}

fn is_color_prefix(input: &[u8]) -> bool {
    !input.is_empty() && (b"\x1b]10;".starts_with(input) || b"\x1b]11;".starts_with(input))
}

#[derive(Debug, Clone, Copy)]
enum EscapeKey {
    Escape,
    AltBracket,
}

#[cfg(feature = "event-stream")]
#[derive(Debug, Default)]
pub(super) struct ColorQueries {
    pending: usize,
    deadline: Option<Instant>,
}

#[cfg(feature = "event-stream")]
impl ColorQueries {
    pub(super) fn begin(&mut self) {
        // A key deadline can expire while its batch's status is still in flight.
        self.pending = self.pending.saturating_add(1);
        self.deadline = Some(Instant::now() + OSC_REPLY_TIMEOUT);
    }

    pub(super) fn finish(&mut self) {
        self.pending = self.pending.saturating_sub(1);
        if self.pending == 0 {
            self.deadline = None;
        }
    }

    fn prefix_deadline(&self, input: &[u8]) -> Option<Instant> {
        self.deadline
            .filter(|deadline| *deadline > Instant::now() && is_color_prefix(input))
    }
}

#[derive(Debug, Default)]
pub(super) struct StartupColors {
    pending: crate::event::PendingColorReplies,
    deadline: Option<Instant>,
    // What the keyboard reader would have emitted before the extra wait.
    held_key: Option<EscapeKey>,
}

impl StartupColors {
    pub(super) fn new(pending: crate::event::PendingColorReplies, timeout: Duration) -> Self {
        Self {
            pending,
            deadline: Some(Instant::now() + timeout.min(OSC_REPLY_TIMEOUT)),
            held_key: None,
        }
    }

    pub(super) fn finish(&mut self, slot: u8) {
        match slot {
            10 => self.pending.foreground = false,
            11 => self.pending.background = false,
            _ => {}
        }
    }

    fn prefix_deadline(&self, input: &[u8]) -> Option<Instant> {
        let matches = self.pending.foreground && b"\x1b]10;".starts_with(input)
            || self.pending.background && b"\x1b]11;".starts_with(input);
        self.deadline
            .filter(|deadline| matches && *deadline > Instant::now())
    }
}

impl Parser {
    pub(super) fn expect_startup_color_registers(&mut self, timeout: Option<Duration>) {
        self.startup_registers = StartupColorRegisters {
            deadline: timeout.map(|timeout| Instant::now() + timeout.min(OSC_REPLY_TIMEOUT)),
            held_escape: None,
        };
    }

    /// Consume a complete register report or release the byte that interrupts one.
    pub(super) fn consume_color_register_byte(&mut self, byte: u8) -> bool {
        if self.startup_registers.deadline.is_none() {
            return false;
        }
        let params = self.buffer.strip_prefix(REGISTER_ITEM);
        let complete = byte == b'S'
            && match params {
                Some([b'1'..=b'3']) => true,
                Some([b'0'..=b'3', b';', value @ ..]) => {
                    !value.is_empty()
                        && value.len() <= MAX_REGISTER_DIGITS
                        && value.iter().all(u8::is_ascii_digit)
                }
                _ => false,
            };
        let interrupted = match params {
            // A DA1 or mode report can share the prefix up to the status.
            Some(b"0") => !matches!(byte, b';' | b'c' | b'$' | b'0'..=b'9'),
            Some([b'0', b';', value @ ..]) => {
                value.iter().all(u8::is_ascii_digit)
                    && (!byte.is_ascii_digit() || value.len() >= MAX_REGISTER_DIGITS)
            }
            _ => false,
        };
        if complete || interrupted {
            self.startup_registers = StartupColorRegisters::default();
            self.clear_pending_escape();
            self.buffer.clear();
        }
        complete
    }

    pub(super) fn buffer_startup_input(&mut self, buffer: &[u8]) {
        self.replayed_color_prefix = false;
        self.advance(buffer, true);
        self.arm_escape_timeout();
    }

    pub(super) fn buffer_replayed_input(&mut self, buffer: &[u8]) {
        self.advance(buffer, true);
        self.replayed_color_prefix = is_color_prefix(&self.buffer);
        self.arm_escape_timeout();
    }

    pub(super) fn buffer_external_input(&mut self, buffer: &[u8]) {
        if buffer.is_empty() {
            return;
        }
        // Process queued continuations before checking for an idle timeout.
        // A fragmented reply can keep making progress across many reads.
        self.advance(buffer, true);
        // A longer tail still contains bytes from the replayed frame. A new
        // Alt+] in this read must get its own, ordinary keyboard deadline.
        self.replayed_color_prefix &=
            self.buffer.len() > buffer.len() && is_color_prefix(&self.buffer);
        self.arm_escape_timeout();
    }

    fn arm_escape_timeout(&mut self) {
        let delay = match self.buffer.as_slice() {
            [0x1b, b']', ..] if self.replayed_color_prefix || self.has_osc_selector() => {
                OSC_REPLY_TIMEOUT
            }
            [0x1b] | [0x1b, b']', ..] => ESCAPE_TIMEOUT,
            [0x1b, b'[', ..] if self.startup_registers.held_escape.is_some() => {
                self.pending_escape_deadline = self.startup_registers.deadline;
                return;
            }
            _ => return,
        };
        self.pending_escape_deadline = Some(Instant::now() + delay);
    }

    fn color_reply_deadline(&self) -> Option<Instant> {
        let deadline = self.startup_colors.prefix_deadline(&self.buffer);
        #[cfg(feature = "event-stream")]
        let deadline = deadline.max(self.color_queries.prefix_deadline(&self.buffer));
        deadline
    }

    /// Return the latest deadline for an outstanding reply that could match the prefix.
    fn reply_deadline(&self) -> Option<Instant> {
        let registers = self.startup_registers.deadline.filter(|deadline| {
            *deadline > Instant::now()
                && (self.buffer == b"\x1b"
                    || (self.startup_registers.held_escape.is_some()
                        && self.buffer.starts_with(b"\x1b[")))
        });
        self.color_reply_deadline().max(registers)
    }

    pub(super) fn clear_pending_escape(&mut self) {
        self.pending_escape_deadline = None;
        self.startup_colors.held_key = None;
        self.startup_registers.held_escape = None;
    }

    #[cfg(feature = "event-stream")]
    pub(super) fn finish_color_handoff(&mut self) {
        self.color_queries = ColorQueries::default();
        // An ordered handoff marker also follows any outstanding startup replies.
        self.startup_colors = StartupColors::default();
        self.startup_registers = StartupColorRegisters::default();
        // A key can follow the marker in the same read. Remove its query
        // extension without extending any existing key or OSC deadline.
        let previous = self.pending_escape_deadline;
        self.arm_escape_timeout();
        self.pending_escape_deadline = previous.min(self.pending_escape_deadline);
    }

    pub(super) fn interrupt_pending_reply(&mut self, byte: u8) {
        if self.startup_colors.held_key.is_some() {
            if let Some(held) = self.startup_registers.held_escape {
                if continues_register_reply(&self.buffer, byte) {
                    if byte == b';' && self.buffer == b"\x1b[?1;0" {
                        // The count selector owns the Escape. The remaining
                        // bytes can now finish or cancel the report.
                        self.clear_pending_escape();
                    }
                    return;
                }
                if matches!(held, RegisterEscape::Registers) {
                    self.resolve_pending_escape();
                    return;
                }
            }
            // A numeric OSC selector can still claim the prefix. This
            // includes duplicate replies and other OSC commands.
            match (self.buffer.as_slice(), byte) {
                (b"\x1b", b']') | ([0x1b, b']', ..], b'0'..=b'9') => {}
                ([0x1b, b']', _, ..], b';') => self.clear_pending_escape(),
                _ => self.resolve_pending_escape(),
            }
        }
        if self.buffer == b"\x1b" && matches!(byte, 0x03 | 0x04) && self.reply_deadline().is_some()
        {
            self.resolve_pending_escape();
        }
        if !self.buffer.starts_with(b"\x1b]") {
            return;
        }
        if matches!(byte, 0x03 | 0x04) {
            self.resolve_pending_escape();
            // An incomplete UTF-8 character must not consume Ctrl+C or Ctrl+D.
            self.buffer.clear();
        } else if self.buffer.ends_with(b"\x1b") && byte != b'\\' {
            // The trailing ESC starts the next key or paste sequence.
            self.buffer.pop();
            self.resolve_pending_escape();
            self.buffer.clear();
            self.buffer.push(0x1b);
        }
    }

    pub(super) fn has_pending_escape_key(&self) -> bool {
        self.pending_escape_deadline.is_some() && !self.has_osc_selector()
    }

    pub(super) fn pending_escape_expired(&self) -> bool {
        self.pending_escape_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn has_osc_selector(&self) -> bool {
        let Some(suffix) = self.buffer.strip_prefix(b"\x1b]") else {
            return false;
        };
        suffix.first().is_some_and(u8::is_ascii_digit)
            && suffix.iter().find(|b| !b.is_ascii_digit()) == Some(&b';')
    }

    /// A late ']' cannot turn an Escape that already timed out into Alt+].
    fn pending_key(&self) -> EscapeKey {
        match self.startup_colors.held_key {
            Some(key) => key,
            None if self.buffer == b"\x1b" => EscapeKey::Escape,
            None => {
                debug_assert!(self.buffer.starts_with(b"\x1b]"));
                EscapeKey::AltBracket
            }
        }
    }

    fn resolve_pending_escape(&mut self) {
        let key = self.pending_key();
        self.clear_pending_escape();
        if self.has_osc_selector() {
            // Keep truncated terminal replies out of keyboard input.
            self.buffer.clear();
            return;
        }
        let (key, consumed) = match key {
            EscapeKey::Escape => (KeyCode::Esc.into(), 1),
            EscapeKey::AltBracket => (KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT), 2),
        };
        self.internal_events
            .push_back(InternalEvent::Event(Event::Key(key)));
        // Decode the suffix exactly as live input, retaining partial UTF-8.
        if self.buffer.len() == consumed {
            self.buffer.clear();
        } else {
            let pending = std::mem::take(&mut self.buffer);
            self.advance(&pending[consumed..], false);
        }
    }

    pub(super) fn finish_pending_escape(&mut self) -> Option<InternalEvent> {
        if self.pending_escape_expired() {
            if let Some(deadline) = self.reply_deadline() {
                // The reader observed an idle gap. Remember the key it would
                // have emitted, even if another fragment arrives before expiry.
                if self.buffer == b"\x1b" {
                    self.startup_registers.held_escape = self
                        .startup_registers
                        .deadline
                        .filter(|deadline| *deadline > Instant::now())
                        .map(|_| {
                            if self.color_reply_deadline().is_some() {
                                RegisterEscape::RegistersOrColor
                            } else {
                                RegisterEscape::Registers
                            }
                        });
                }
                self.startup_colors.held_key = Some(self.pending_key());
                self.pending_escape_deadline = Some(deadline);
            } else {
                self.resolve_pending_escape();
            }
        }
        self.next()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use crate::event::{source::EventSource, sys::unix::parse::parse_event};

    use super::*;

    pub(super) fn key(c: char, modifiers: KeyModifiers) -> InternalEvent {
        InternalEvent::Event(Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers)))
    }

    pub(super) fn alt_bracket() -> InternalEvent {
        key(']', KeyModifiers::ALT)
    }

    fn check_every_split(input: &[u8], expected: &[InternalEvent]) {
        for split in 0..=input.len() {
            let mut parser = Parser::default();
            parser.buffer_external_input(&input[..split]);
            parser.buffer_external_input(&input[split..]);
            assert_eq!(parser.collect::<Vec<_>>(), expected, "split {split}");
        }
    }

    #[test]
    fn live_reader_delivers_alt_bracket_and_text_without_another_write() {
        for text in ["", "fast", "10é🦀"] {
            let (mut reader, mut writer) = super::super::tests::source_with_input();
            write!(writer, "\x1b]{text}").unwrap();
            assert_eq!(
                reader.try_read(Some(Duration::from_secs(1))).unwrap(),
                Some(alt_bracket())
            );
            for c in text.chars() {
                assert_eq!(
                    reader.try_read(Some(Duration::ZERO)).unwrap(),
                    Some(key(c, KeyModifiers::NONE))
                );
            }
            assert_eq!(reader.try_read(Some(Duration::ZERO)).unwrap(), None);
        }
    }

    #[test]
    fn alt_bracket_preserves_interrupts_without_waiting_for_a_timeout() {
        for (byte, c) in [(3, 'c'), (4, 'd')] {
            for text in ["", "fast"] {
                let mut input = format!("\x1b]{text}").into_bytes();
                input.push(byte);
                let mut expected = vec![alt_bracket()];
                expected.extend(text.chars().map(|c| key(c, KeyModifiers::NONE)));
                expected.push(key(c, KeyModifiers::CONTROL));
                check_every_split(&input, &expected);
            }
        }
        check_every_split(
            b"\x1b]\x1b[99;5u",
            &[alt_bracket(), key('c', KeyModifiers::CONTROL)],
        );
    }

    #[test]
    fn partial_utf8_after_alt_bracket_survives_timeout() {
        let mut parser = Parser::default();
        parser.buffer_external_input(b"\x1b]\xc3");
        *parser.pending_escape_deadline.as_mut().unwrap() = Instant::now();
        assert_eq!(parser.finish_pending_escape(), Some(alt_bracket()));
        parser.buffer_external_input(b"\xa9");
        assert_eq!(parser.collect::<Vec<_>>(), [key('é', KeyModifiers::NONE)]);
    }

    #[test]
    fn replayed_bare_escape_keeps_its_keyboard_deadline() {
        let (mut reader, _writer) = super::super::tests::source_with_input();
        reader.buffer_input(b"\x1b", &mut Default::default());
        assert_eq!(
            reader.try_read(Some(Duration::from_secs(1))).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
    }

    #[test]
    fn replayed_color_selector_survives_delayed_fragments() {
        for terminator in [b"\x07".as_slice(), b"\x1b\\"] {
            for (slot, replayed, queued) in [
                (10, b"\x1b]".as_slice(), b"".as_slice()),
                (11, b"\x1b]", b""),
                (11, b"\x1b", b"]"),
            ] {
                let (mut reader, mut writer) = super::super::tests::source_with_input();
                // Queue the continuation before starting the bare Escape deadline.
                writer.write_all(queued).unwrap();
                reader.buffer_input(replayed, &mut Default::default());
                for digit in slot.to_string().bytes() {
                    assert_eq!(reader.try_read(Some(ESCAPE_TIMEOUT * 3)).unwrap(), None);
                    writer.write_all(&[digit]).unwrap();
                }
                assert_eq!(reader.try_read(Some(ESCAPE_TIMEOUT * 3)).unwrap(), None);
                writer.write_all(b";rgb:ff/00/00").unwrap();
                writer.write_all(terminator).unwrap();
                writer.write_all(b"m\x1b]").unwrap();
                let mut reply = format!("\x1b]{slot};rgb:ff/00/00").into_bytes();
                reply.extend_from_slice(terminator);
                for expected in [
                    parse_event(&reply, false).unwrap().unwrap(),
                    key('m', KeyModifiers::NONE),
                    alt_bracket(),
                ] {
                    assert_eq!(
                        reader.try_read(Some(Duration::from_secs(1))).unwrap(),
                        Some(expected)
                    );
                }
            }
        }
    }

    #[test]
    fn replayed_color_prefix_does_not_hold_interrupts() {
        for (byte, c) in [(3, 'c'), (4, 'd')] {
            let (mut reader, mut writer) = super::super::tests::source_with_input();
            reader.buffer_input(b"\x1b]", &mut Default::default());
            writer.write_all(&[byte]).unwrap();
            for expected in [alt_bracket(), key(c, KeyModifiers::CONTROL)] {
                assert_eq!(
                    reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn fragmented_color_replies_do_not_become_keys() {
        for reply in [
            b"\x1b]10;rgb:ff/00/00\x07".as_slice(),
            b"\x1b]11;rgb:ff/00/00\x1b\\",
        ] {
            let event = parse_event(reply, false).unwrap().unwrap();
            assert!(matches!(event, InternalEvent::OscColor { .. }));
            check_every_split(reply, &[event]);
        }
    }

    #[cfg(feature = "event-stream")]
    #[test]
    fn live_color_query_preserves_typing_and_interrupts_after_escape() {
        let mut parser = Parser::default();
        parser.color_queries.begin();
        parser.buffer_external_input(b"\x1b");
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(parser.finish_pending_escape(), None);
        parser.buffer_external_input(b"Open");
        assert_eq!(parser.next(), parse_event(b"\x1b", false).unwrap());
        for byte in b"Open" {
            assert_eq!(parser.next(), parse_event(&[*byte], false).unwrap());
        }
        for (byte, c) in [(3, 'c'), (4, 'd')] {
            parser.buffer_external_input(&[0x1b, byte]);
            assert_eq!(parser.next(), parse_event(b"\x1b", false).unwrap());
            assert_eq!(parser.next(), Some(key(c, KeyModifiers::CONTROL)));
        }
        assert_eq!(parser.next(), None);
    }

    #[cfg(feature = "event-stream")]
    #[test]
    fn outstanding_color_query_protects_the_selector_until_its_status_reply() {
        let (mut reader, mut writer) = super::super::tests::source_with_input();
        reader.expect_color_replies();
        // Expiry restores the keyboard timeout without cancelling an in-flight status.
        reader.parser.color_queries.deadline = Some(Instant::now());
        writer.write_all(b"\x1b]").unwrap();
        assert_eq!(
            reader.try_read(Some(Duration::from_secs(1))).unwrap(),
            Some(alt_bracket())
        );
        reader.expect_color_replies();
        writer.write_all(b"\x1b[?2031;1$y\x1b]").unwrap();
        assert_eq!(
            reader.try_read(Some(Duration::from_secs(1))).unwrap(),
            Some(InternalEvent::ColorSchemeReporting(1))
        );
        assert_eq!(reader.try_read(Some(ESCAPE_TIMEOUT * 3)).unwrap(), None);
        writer
            .write_all(b"11;rgb:ff/ff/ff\x07\x1b[?2031;1$y\x1b]")
            .unwrap();
        let reply = parse_event(b"\x1b]11;rgb:ff/ff/ff\x07", false).unwrap();
        for event in [
            reply,
            Some(InternalEvent::ColorSchemeReporting(1)),
            Some(alt_bracket()),
        ] {
            assert_eq!(
                reader.try_read(Some(Duration::from_secs(1))).unwrap(),
                event
            );
        }
        assert_eq!(reader.try_read(Some(Duration::ZERO)).unwrap(), None);
    }

    #[test]
    fn split_enhanced_interrupt_gets_its_own_escape_window() {
        let mut parser = Parser::default();
        parser.buffer_external_input(b"\x1b]");
        parser.pending_escape_deadline = Some(Instant::now());
        parser.buffer_external_input(b"\x1b");
        parser.buffer_external_input(b"[99;5u");
        assert_eq!(
            parser.collect::<Vec<_>>(),
            [alt_bracket(), key('c', KeyModifiers::CONTROL)]
        );
    }

    #[cfg(feature = "event-stream")]
    #[test]
    fn transition_discard_waits_for_escape_but_strict_discard_quarantines_it() {
        use crate::event::{InputDiscardStatus, filter::EventFilter, read::InternalEventReader};

        let (source, _writer) = super::super::tests::source_with_input();
        let mut reader = InternalEventReader::with_test_source(source);
        assert!(reader.prepare_color_query());
        reader.buffer_input(b"\x1b").unwrap();
        assert_eq!(
            reader.discard_buffered_input_after_poll().unwrap(),
            InputDiscardStatus::ControlSequenceInProgress
        );
        reader.buffer_input(b"y").unwrap();
        assert_eq!(
            reader.try_read(&EventFilter),
            Some(key('y', KeyModifiers::ALT))
        );

        reader.buffer_input(b"\x1b").unwrap();
        assert_eq!(
            reader.discard_buffered_input().unwrap(),
            InputDiscardStatus::BracketedPasteInProgress
        );
        reader.buffer_input(b"yx").unwrap();
        assert_eq!(
            reader.try_read(&EventFilter),
            Some(key('x', KeyModifiers::NONE))
        );
    }

    #[cfg(feature = "event-stream")]
    #[test]
    fn handoff_releases_a_key_buffered_after_the_marker_when_a_status_was_lost() {
        let (mut reader, mut writer) = super::super::tests::source_with_input();
        reader.expect_color_replies();
        writer.write_all(b"\x1b[?62;22c\x1b]").unwrap();
        assert_eq!(
            reader.try_read(Some(Duration::from_secs(1))).unwrap(),
            Some(InternalEvent::PrimaryDeviceAttributes)
        );
        reader.finish_color_handoff();
        assert_eq!(
            reader.try_read(Some(Duration::from_secs(1))).unwrap(),
            Some(alt_bracket())
        );
    }

    #[test]
    fn queued_color_reply_keeps_progress_across_expired_deadlines() {
        let mut parser = Parser::default();
        parser.buffer_external_input(b"\x1b]");
        for fragment in [b"1".as_slice(), b"1;rgb:", b"ff/00/00", b"\x07"] {
            // Model a descheduled reader resuming with bytes already queued.
            parser.pending_escape_deadline = Some(Instant::now());
            parser.buffer_external_input(fragment);
        }
        assert!(matches!(
            parser.next(),
            Some(InternalEvent::OscColor { slot: 11, .. })
        ));
        assert_eq!(parser.next(), None);
    }

    #[test]
    fn truncated_osc_drops_reply_bytes_and_preserves_fresh_input() {
        let mut parser = Parser::default();
        parser.buffer_external_input(b"\x1b]10;");
        parser.buffer_external_input(b"rgb:ff/");
        assert!(parser.pending_escape_deadline.is_some());
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(parser.finish_pending_escape(), None);
        parser.buffer_external_input(b"x");
        assert_eq!(parser.collect::<Vec<_>>(), [key('x', KeyModifiers::NONE)]);
        check_every_split(
            b"\x1b]52;c;unfinished\x03",
            &[key('c', KeyModifiers::CONTROL)],
        );
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn alt_bracket_preserves_the_next_bracketed_paste() {
        check_every_split(
            b"\x1b]\x1b[200~literal\x1b]\x03\x1b[201~",
            &[
                alt_bracket(),
                InternalEvent::Event(Event::Paste("literal\x1b]\x03".into())),
            ],
        );
    }
}

#[cfg(test)]
mod startup_color_tests {
    use std::io::Write;

    use crate::event::{PendingColorReplies, source::EventSource, sys::unix::parse::parse_event};

    use super::tests::key;
    use super::*;

    const FOREGROUND: PendingColorReplies = PendingColorReplies {
        foreground: true,
        background: false,
    };

    #[test]
    fn truncated_register_reply_preserves_every_typed_key() {
        for prefix in [b"\x1b[?1;0".as_slice(), b"\x1b[?1;0;", b"\x1b[?1;0;409"] {
            let mut parser = Parser::default();
            parser.expect_startup_color_registers(Some(Duration::from_secs(2)));
            parser.buffer_startup_input(prefix);
            parser.buffer_external_input("blue lake 🦀".as_bytes());
            let expected: Vec<_> = "blue lake 🦀"
                .chars()
                .map(|c| key(c, KeyModifiers::NONE))
                .collect();
            assert_eq!(parser.collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn primary_device_attributes_can_share_the_register_prefix() {
        let mut parser = Parser::default();
        parser.expect_startup_color_registers(Some(Duration::from_secs(2)));
        parser.buffer_startup_input(b"\x1b[?1;0");
        parser.buffer_external_input(b"c");
        assert_eq!(parser.next(), parse_event(b"\x1b[?1;0c", false).unwrap());
        assert!(parser.startup_registers.deadline.is_some());
    }

    #[test]
    fn delayed_register_reply_after_lone_escape_does_not_become_input() {
        let (mut reader, mut writer) = super::super::tests::source_with_input();
        reader.expect_startup_color_registers(Some(Duration::from_secs(2)));
        writer.write_all(b"Q\x1b").unwrap();
        assert_eq!(
            reader.try_read(Some(Duration::from_millis(100))).unwrap(),
            Some(key('Q', KeyModifiers::NONE))
        );
        // Poll past the usual keyboard deadline before the rest of the reply arrives.
        assert_eq!(reader.try_read(Some(ESCAPE_TIMEOUT * 3)).unwrap(), None);
        writer.write_all(b"[?1;0;4096Sblue lake\x1b").unwrap();
        for c in "blue lake".chars() {
            assert_eq!(
                reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                Some(key(c, KeyModifiers::NONE))
            );
        }
        // A completed report no longer delays a genuine Escape.
        assert_eq!(
            reader.try_read(Some(Duration::from_millis(100))).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
        assert_eq!(reader.try_read(Some(Duration::ZERO)).unwrap(), None);
    }

    #[test]
    fn unrelated_typing_releases_escape_after_a_possible_register_prefix() {
        for (first, last) in [("[?1;", "x"), ("]10;", "text"), ("", "🦀")] {
            let mut parser = Parser::default();
            parser.expect_startup_color_registers(Some(Duration::from_secs(2)));
            parser.buffer_external_input(b"\x1b");
            parser.pending_escape_deadline = Some(Instant::now());
            assert_eq!(parser.finish_pending_escape(), None);
            parser.buffer_external_input(first.as_bytes());
            parser.buffer_external_input(last.as_bytes());
            let expected = std::iter::once(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
                .chain(
                    first
                        .chars()
                        .chain(last.chars())
                        .map(|c| key(c, KeyModifiers::NONE)),
                )
                .collect::<Vec<_>>();
            assert_eq!(parser.collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn a_register_reply_does_not_renew_the_escape_hold() {
        let mut parser = Parser::default();
        parser.expect_startup_color_registers(Some(Duration::from_secs(2)));
        parser.buffer_external_input(b"\x1b");
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(parser.finish_pending_escape(), None);
        let expires = parser.pending_escape_deadline;

        parser.buffer_external_input(b"[?1;");
        assert_eq!(parser.pending_escape_deadline, expires);
        parser.startup_registers.deadline = Some(Instant::now());
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(
            parser.finish_pending_escape(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
        assert_eq!(
            parser.collect::<Vec<_>>(),
            "[?1;"
                .chars()
                .map(|c| key(c, KeyModifiers::NONE))
                .collect::<Vec<_>>()
        );
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn armed_register_report_does_not_change_literal_paste() {
        let mut parser = Parser::default();
        parser.expect_startup_color_registers(Some(Duration::from_secs(2)));
        parser.buffer_startup_input(b"\x1b[200~\x1b[?1;0;");
        parser.buffer_external_input(b"4096S\x1b[201~");
        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::Paste(
                "\x1b[?1;0;4096S".to_owned()
            )))
        );
        assert_eq!(parser.next(), None);
    }

    #[test]
    fn explicit_replay_respects_empty_and_expired_budgets() {
        for pending in [
            PendingColorReplies::default(),
            PendingColorReplies {
                foreground: false,
                background: true,
            },
        ] {
            let (mut reader, _writer) = super::super::tests::source_with_input();
            reader.buffer_input_with_pending_color_replies(
                b"\x1b]",
                pending,
                Duration::ZERO,
                &mut Default::default(),
            );
            assert_eq!(
                reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                    KeyCode::Char(']'),
                    KeyModifiers::ALT
                ))))
            );
        }
    }

    #[test]
    fn delayed_typing_after_escape_is_not_a_key_sequence() {
        for text in ["x", "Open", "[A", "]1x"] {
            let (mut reader, mut writer) = super::super::tests::source_with_input();
            reader.buffer_input_with_pending_color_replies(
                b"\x1b",
                FOREGROUND,
                Duration::from_secs(1),
                &mut Default::default(),
            );
            assert_eq!(reader.try_read(Some(ESCAPE_TIMEOUT * 3)).unwrap(), None);
            writer.write_all(text.as_bytes()).unwrap();
            for byte in b"\x1b".iter().chain(text.as_bytes()) {
                assert_eq!(
                    reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                    parse_event(std::slice::from_ref(byte), false).unwrap(),
                    "input {text:?}"
                );
            }
            assert_eq!(reader.try_read(Some(Duration::ZERO)).unwrap(), None);
        }
    }

    #[test]
    fn queued_continuation_still_wins_before_an_idle_poll() {
        let (mut reader, mut writer) = super::super::tests::source_with_input();
        reader.expect_startup_color_replies(FOREGROUND, Duration::from_secs(1));
        reader.parser.buffer_external_input(b"\x1b");
        reader.parser.pending_escape_deadline = Some(Instant::now());
        writer.write_all(b"[A").unwrap();
        assert_eq!(
            reader.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Up.into())))
        );
    }

    fn after_keyboard_timeout(prefix: &[u8]) -> Parser {
        let mut parser = Parser {
            startup_colors: StartupColors::new(FOREGROUND, Duration::from_secs(1)),
            ..Parser::default()
        };
        parser.buffer_external_input(prefix);
        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(parser.finish_pending_escape(), None);
        parser
    }

    #[test]
    fn delayed_bracket_keeps_the_original_key_across_reads() {
        for (prefix, suffix) in [(b"\x1b".as_slice(), b"]1".as_slice()), (b"\x1b]", b"1")] {
            let mut parser = after_keyboard_timeout(prefix);
            parser.buffer_external_input(suffix);
            parser.pending_escape_deadline = Some(Instant::now());
            assert_eq!(parser.finish_pending_escape(), None);
            parser.buffer_external_input(b"x");
            if prefix == b"\x1b" {
                assert_eq!(parser.next(), parse_event(b"\x1b", false).unwrap());
                assert_eq!(parser.next(), parse_event(b"]", false).unwrap());
            } else {
                assert_eq!(parser.next(), Some(super::tests::alt_bracket()));
            }
            assert_eq!(parser.next(), parse_event(b"1", false).unwrap());
            assert_eq!(parser.next(), parse_event(b"x", false).unwrap());
            assert_eq!(parser.next(), None);
        }
    }

    #[test]
    fn unrelated_osc_replies_stay_out_of_keyboard_input() {
        let mut parser = after_keyboard_timeout(b"\x1b");
        parser.buffer_external_input(b"]52;");
        parser.buffer_external_input(b"payload\x07x");
        assert_eq!(parser.next(), parse_event(b"x", false).unwrap());
        assert_eq!(parser.next(), None);
        assert!(parser.startup_colors.pending.foreground);
    }

    #[test]
    fn entirely_late_color_reply_survives_active_reads_after_a_key() {
        for slot in [10, 11] {
            for prefix in [b"\x1b".as_slice(), b"\x1b]", b"\x1b]1"] {
                for end in [b"\x07".as_slice(), b"\x1b\\"] {
                    let (mut reader, mut writer) = super::super::tests::source_with_input();
                    reader.expect_startup_color_replies(
                        PendingColorReplies {
                            foreground: slot == 10,
                            background: slot == 11,
                        },
                        Duration::from_secs(1),
                    );
                    reader.buffer_input(b"", &mut Default::default());
                    writer.write_all(b"Q").unwrap();
                    assert!(matches!(
                        reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                        Some(InternalEvent::Event(Event::Key(KeyEvent {
                            code: KeyCode::Char('Q'),
                            ..
                        })))
                    ));
                    writer.write_all(prefix).unwrap();
                    let until = Instant::now() + Duration::from_millis(60);
                    while Instant::now() < until {
                        assert_eq!(
                            reader.try_read(Some(Duration::from_millis(5))).unwrap(),
                            None
                        );
                    }
                    let mut reply = format!("\x1b]{slot};rgb:1111/2222/3333").into_bytes();
                    reply.extend_from_slice(end);
                    writer.write_all(&reply[prefix.len()..]).unwrap();
                    assert!(
                        matches!(reader.try_read(Some(Duration::from_millis(100))).unwrap(), Some(InternalEvent::OscColor { slot: actual, .. }) if actual == slot)
                    );
                    writer.write_all(b"\x1b]").unwrap();
                    assert_eq!(
                        reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                        Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                            KeyCode::Char(']'),
                            KeyModifiers::ALT
                        ))))
                    );
                }
            }
        }
    }

    #[test]
    fn startup_slots_retire_independently_even_for_unsupported_payloads() {
        let mut parser = Parser {
            startup_colors: StartupColors::new(
                PendingColorReplies {
                    foreground: true,
                    background: true,
                },
                Duration::from_secs(1),
            ),
            ..Parser::default()
        };
        parser.buffer_external_input(b"\x1b]10;unsupported\x07");
        assert!(!parser.startup_colors.pending.foreground);
        assert!(parser.startup_colors.pending.background);
        parser.buffer_external_input(b"\x1b]10;again\x07");
        assert!(parser.startup_colors.pending.background);
        #[cfg(feature = "bracketed-paste")]
        {
            parser.buffer_external_input(b"\x1b[200~\x1b]11;paste\x07\x1b[201~");
            assert!(parser.startup_colors.pending.background);
        }
        parser.buffer_external_input(b"\x1b]11;unsupported\x1b\\\x1b]");
        assert!(!parser.startup_colors.pending.background);
        assert!(
            parser.pending_escape_deadline.unwrap() <= Instant::now() + Duration::from_millis(25)
        );
    }

    #[test]
    fn startup_budget_does_not_renew_and_interrupts_remain_responsive() {
        let (mut reader, mut writer) = super::super::tests::source_with_input();
        reader.expect_startup_color_replies(
            PendingColorReplies {
                foreground: false,
                background: true,
            },
            Duration::from_millis(60),
        );
        writer.write_all(b"\x1b]").unwrap();
        let start = Instant::now();
        assert_eq!(
            reader.try_read(Some(Duration::from_millis(250))).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyEvent::new(
                KeyCode::Char(']'),
                KeyModifiers::ALT
            ))))
        );
        assert!(start.elapsed() < Duration::from_millis(200));
        for key in [0x03, 0x04] {
            reader.expect_startup_color_replies(
                PendingColorReplies {
                    foreground: true,
                    background: true,
                },
                Duration::from_secs(1),
            );
            writer.write_all(b"\x1b").unwrap();
            let until = Instant::now() + Duration::from_millis(60);
            while Instant::now() < until {
                assert_eq!(
                    reader.try_read(Some(Duration::from_millis(5))).unwrap(),
                    None
                );
            }
            writer.write_all(&[key]).unwrap();
            assert!(matches!(
                reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                Some(InternalEvent::Event(Event::Key(KeyEvent {
                    code: KeyCode::Esc,
                    ..
                })))
            ));
            assert!(matches!(
                reader.try_read(Some(Duration::from_millis(100))).unwrap(),
                Some(InternalEvent::Event(Event::Key(KeyEvent {
                    modifiers: KeyModifiers::CONTROL,
                    ..
                })))
            ));
        }
    }
}
