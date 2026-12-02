use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

use mio::{Events, Interest, Poll, Token, unix::SourceFd};
use signal_hook_mio::v1_0::Signals;

use super::{DiscardedSequence, SGR_MOUSE, advance_sgr_mouse};
use crate::event::source::ReadGoal;
#[cfg(feature = "event-stream")]
use crate::event::sys::Waker;
use crate::event::{
    Event, InputDiscardStatus, internal::InternalEvent, source::EventSource,
    sys::unix::parse::parse_event, timeout::PollTimeout,
};
use crate::terminal::sys::file_descriptor::{FileDesc, tty_fd};

// Tokens to identify file descriptor
const TTY_TOKEN: Token = Token(0);
const SIGNAL_TOKEN: Token = Token(1);
#[cfg(feature = "event-stream")]
const WAKE_TOKEN: Token = Token(2);

// I (@zrzka) wasn't able to read more than 1_022 bytes when testing
// reading on macOS/Linux -> we don't need bigger buffer and 1k of bytes
// is enough.
const TTY_BUFFER_SIZE: usize = 1_024;
const BRACKETED_PASTE_START: &[u8] = b"\x1b[200~";
const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";

#[path = "pending_escape.rs"]
mod pending_escape;

pub(crate) struct UnixInternalEventSource {
    poll: Poll,
    events: Events,
    pending_events: VecDeque<Token>,
    parser: Parser,
    tty_buffer: [u8; TTY_BUFFER_SIZE],
    tty_fd: FileDesc<'static>,
    signals: Signals,
    #[cfg(feature = "event-stream")]
    waker: Waker,
}

impl UnixInternalEventSource {
    pub fn new() -> io::Result<Self> {
        UnixInternalEventSource::from_file_descriptor(tty_fd()?)
    }

    pub(crate) fn from_file_descriptor(input_fd: FileDesc<'static>) -> io::Result<Self> {
        let poll = Poll::new()?;
        let registry = poll.registry();

        let tty_raw_fd = input_fd.raw_fd();
        let mut tty_ev = SourceFd(&tty_raw_fd);
        registry.register(&mut tty_ev, TTY_TOKEN, Interest::READABLE)?;

        let mut signals = Signals::new([signal_hook::consts::SIGWINCH])?;
        registry.register(&mut signals, SIGNAL_TOKEN, Interest::READABLE)?;

        #[cfg(feature = "event-stream")]
        let waker = Waker::new(registry, WAKE_TOKEN)?;

        Ok(UnixInternalEventSource {
            poll,
            events: Events::with_capacity(3),
            pending_events: VecDeque::with_capacity(3),
            parser: Parser::default(),
            tty_buffer: [0u8; TTY_BUFFER_SIZE],
            tty_fd: input_fd,
            signals,
            #[cfg(feature = "event-stream")]
            waker,
        })
    }
}

impl EventSource for UnixInternalEventSource {
    fn try_read(&mut self, timeout: Option<Duration>) -> io::Result<Option<InternalEvent>> {
        self.read_until(timeout, ReadGoal::Event)
    }

    fn read_until(
        &mut self,
        timeout: Option<Duration>,
        goal: ReadGoal,
    ) -> io::Result<Option<InternalEvent>> {
        if let Some(event) = self.parser.next() {
            return Ok(Some(event));
        }
        let timeout = PollTimeout::new(timeout);

        loop {
            if goal.boundary_reached(self) {
                return Ok(None);
            }
            // Finish the previous readiness batch before returning to a readable TTY. A wake
            // behind a cursor reply must still interrupt a filtered, otherwise unbounded poll.
            let resuming_batch = !self.pending_events.is_empty();
            if !resuming_batch {
                let poll_timeout = self.parser.poll_timeout(timeout.leftover());
                if let Err(e) = self.poll.poll(&mut self.events, poll_timeout) {
                    // Mio will throw an interrupted error in case of cursor position retrieval. We need to retry until it succeeds.
                    // Previous versions of Mio (< 0.7) would automatically retry the poll call if it was interrupted (if EINTR was returned).
                    // https://docs.rs/mio/0.7.0/mio/struct.Poll.html#notes
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    } else {
                        return Err(e);
                    }
                }
                if self.events.is_empty() {
                    // The keyboard deadline can expire while the reader is
                    // still waiting for a startup color reply.
                    let event = self.parser.finish_pending_escape();
                    if event.is_none() && self.parser.has_pending_escape_key() && !timeout.elapsed()
                    {
                        continue;
                    }
                    return Ok(event);
                }
                self.pending_events
                    .extend(self.events.iter().map(mio::event::Event::token));
            }

            while let Some(token) = self.pending_events.pop_front() {
                match token {
                    TTY_TOKEN => {
                        // An external input owner may have drained this readiness edge.
                        if resuming_batch && super::unread_bytes(&self.tty_fd)? == 0 {
                            continue;
                        }
                        loop {
                            match self.tty_fd.read(&mut self.tty_buffer) {
                                Ok(0) => break,
                                Ok(read_count) => self
                                    .parser
                                    .buffer_external_input(&self.tty_buffer[..read_count]),
                                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                    continue;
                                }
                                Err(error) => return Err(error),
                            }

                            let unread_bytes = super::unread_bytes(&self.tty_fd)?;
                            let event = self.parser.next();
                            if event.is_some() || (unread_bytes > 0 && timeout.elapsed()) {
                                if unread_bytes > 0 {
                                    self.pending_events.push_back(TTY_TOKEN);
                                }
                                return Ok(event.or_else(|| self.parser.finish_pending_escape()));
                            }
                            if unread_bytes == 0 {
                                break;
                            }
                        }
                    }
                    SIGNAL_TOKEN => {
                        if self.signals.pending().next() == Some(signal_hook::consts::SIGWINCH) {
                            // TODO Should we remove tput?
                            //
                            // This can take a really long time, because terminal::size can
                            // launch new process (tput) and then it parses its output. It's
                            // not a really long time from the absolute time point of view, but
                            // it's a really long time from an async executor's point of view.
                            let new_size = crate::terminal::size()?;
                            return Ok(Some(InternalEvent::Event(Event::Resize(
                                new_size.0, new_size.1,
                            ))));
                        }
                    }
                    #[cfg(feature = "event-stream")]
                    WAKE_TOKEN => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "Poll operation was woken up by `Waker::wake`",
                        ));
                    }
                    _ => unreachable!("Synchronize Evented handle registration & token handling"),
                }
            }

            // Processing above can take some time, check if timeout expired
            if timeout.elapsed() {
                return Ok(self.parser.finish_pending_escape());
            }
        }
    }

    fn expect_startup_color_replies(
        &mut self,
        pending: crate::event::PendingColorReplies,
        timeout: Duration,
    ) {
        self.parser.startup_colors = pending_escape::StartupColors::new(pending, timeout);
    }

    fn buffer_input_with_pending_color_replies(
        &mut self,
        input: &[u8],
        pending: crate::event::PendingColorReplies,
        timeout: Duration,
        events: &mut VecDeque<InternalEvent>,
    ) {
        self.expect_startup_color_replies(pending, timeout);
        self.parser.buffer_startup_input(input);
        events.extend(
            self.parser
                .by_ref()
                .filter(|event| matches!(event, InternalEvent::Event(_))),
        );
    }

    fn has_pending_escape(&self) -> bool {
        self.parser.has_pending_escape_key()
    }

    fn buffer_input(&mut self, input: &[u8], events: &mut VecDeque<InternalEvent>) {
        self.parser.buffer_replayed_input(input);
        events.extend(
            self.parser
                .by_ref()
                .filter(|event| matches!(event, InternalEvent::Event(_))),
        );
    }

    fn discard_buffered_input(&mut self) -> InputDiscardStatus {
        self.parser.discard_buffered_input()
    }

    #[cfg(feature = "event-stream")]
    fn expect_color_replies(&mut self) {
        self.parser.color_queries.begin();
    }

    #[cfg(feature = "event-stream")]
    fn prepare_cell_size_query(&mut self) -> bool {
        self.can_query() && self.parser.expect_cell_size_reply()
    }

    #[cfg(feature = "event-stream")]
    fn finish_color_handoff(&mut self) {
        self.parser.finish_color_handoff();
    }

    #[cfg(feature = "event-stream")]
    fn can_query(&self) -> bool {
        self.parser.buffer.is_empty()
            && self.parser.discarded_sequence.is_none()
            && !self
                .parser
                .internal_events
                .iter()
                .any(InternalEvent::is_palette_report)
            && matches!(super::unread_bytes(&self.tty_fd), Ok(0))
    }

    #[cfg(feature = "event-stream")]
    fn discard_matching(&mut self, matches: fn(&InternalEvent) -> bool) {
        self.parser.internal_events.retain(|event| !matches(event));
    }

    #[cfg(feature = "event-stream")]
    fn waker(&self) -> Waker {
        self.waker.clone()
    }
}

//
// Following `Parser` structure exists for two reasons:
//
//  * mimic anes Parser interface
//  * move the advancing, parsing, ... stuff out of the `try_read` method
//
#[derive(Debug)]
struct Parser {
    buffer: Vec<u8>,
    internal_events: VecDeque<InternalEvent>,
    pending_escape_deadline: Option<Instant>,
    replayed_color_prefix: bool,
    #[cfg(feature = "event-stream")]
    color_queries: pending_escape::ColorQueries,
    #[cfg(feature = "event-stream")]
    cell_query: pending_escape::CellSizeQuery,
    startup_colors: pending_escape::StartupColors,
    discarded_sequence: Option<DiscardedSequence>,
}

impl Default for Parser {
    fn default() -> Self {
        Parser {
            // This buffer is used for -> 1 <- ANSI escape sequence. Are we
            // aware of any ANSI escape sequence that is bigger? Can we make
            // it smaller?
            //
            // Probably not worth spending more time on this as "there's a plan"
            // to use the anes crate parser.
            buffer: Vec::with_capacity(256),
            // TTY_BUFFER_SIZE is 1_024 bytes. How many ANSI escape sequences can
            // fit? What is an average sequence length? Let's guess here
            // and say that the average ANSI escape sequence length is 8 bytes. Thus
            // the buffer size should be 1024/8=128 to avoid additional allocations
            // when processing large amounts of data.
            //
            // There's no need to make it bigger, because when you look at the `try_read`
            // method implementation, all events are consumed before the next TTY_BUFFER
            // is processed -> events pushed.
            internal_events: VecDeque::with_capacity(128),
            pending_escape_deadline: None,
            replayed_color_prefix: false,
            #[cfg(feature = "event-stream")]
            color_queries: pending_escape::ColorQueries::default(),
            #[cfg(feature = "event-stream")]
            cell_query: pending_escape::CellSizeQuery::default(),
            startup_colors: pending_escape::StartupColors::default(),
            discarded_sequence: None,
        }
    }
}

impl Parser {
    fn discard_buffered_input(&mut self) -> InputDiscardStatus {
        if self.discarded_sequence.is_none() {
            if self.buffer.starts_with(BRACKETED_PASTE_START) {
                let matched = (1..BRACKETED_PASTE_END.len())
                    .rev()
                    .find(|&matched| self.buffer.ends_with(&BRACKETED_PASTE_END[..matched]))
                    .unwrap_or(0);
                self.discarded_sequence = Some(DiscardedSequence::PasteBody(matched));
            } else if !self.buffer.is_empty() && BRACKETED_PASTE_START.starts_with(&self.buffer) {
                self.discarded_sequence = Some(DiscardedSequence::PasteStart(self.buffer.len()));
            } else if self.buffer.starts_with(b"\x1b]") {
                self.discarded_sequence = Some(if self.buffer.ends_with(b"\x1b") {
                    DiscardedSequence::OscEscape
                } else {
                    DiscardedSequence::OscBody
                });
            } else if self.buffer.starts_with(b"\x1b[M") {
                self.discarded_sequence = Some(DiscardedSequence::X10Mouse(6 - self.buffer.len()));
            } else if self.buffer.starts_with(b"\x1b[") {
                self.discarded_sequence = Some(DiscardedSequence::Csi);
            } else if self.buffer.starts_with(b"\x1bO") {
                self.discarded_sequence = Some(DiscardedSequence::Ss3);
            }
        }
        // Retain the parameters so a delayed NaN still belongs to this report.
        if !self.buffer.starts_with(SGR_MOUSE) {
            self.buffer.clear();
        }
        self.internal_events
            .retain(crate::event::read::is_cell_size_report);
        self.clear_pending_escape();
        match self.discarded_sequence {
            Some(DiscardedSequence::PasteStart(_) | DiscardedSequence::PasteBody(_)) => {
                InputDiscardStatus::BracketedPasteInProgress
            }
            Some(_) => InputDiscardStatus::ControlSequenceInProgress,
            None => InputDiscardStatus::Complete,
        }
    }

    fn poll_timeout(&self, timeout: Option<Duration>) -> Option<Duration> {
        let Some(deadline) = self.pending_escape_deadline else {
            return timeout;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        Some(timeout.map_or(remaining, |timeout| timeout.min(remaining)))
    }

    fn advance(&mut self, buffer: &[u8], more: bool) {
        self.pending_escape_deadline = None;
        for (idx, byte) in buffer.iter().enumerate() {
            if advance_sgr_mouse(&mut self.buffer, &mut self.discarded_sequence, *byte) {
                continue;
            }
            if let Some(discarded_sequence) = self.discarded_sequence {
                self.discarded_sequence = match discarded_sequence {
                    DiscardedSequence::PasteStart(matched)
                        if *byte == BRACKETED_PASTE_START[matched] =>
                    {
                        if matched + 1 == BRACKETED_PASTE_START.len() {
                            Some(DiscardedSequence::PasteBody(0))
                        } else {
                            Some(DiscardedSequence::PasteStart(matched + 1))
                        }
                    }
                    DiscardedSequence::PasteStart(_) if *byte == BRACKETED_PASTE_START[0] => {
                        Some(DiscardedSequence::PasteStart(1))
                    }
                    DiscardedSequence::PasteStart(1) if *byte == b']' => {
                        Some(DiscardedSequence::OscBody)
                    }
                    DiscardedSequence::PasteStart(1) if *byte == b'O' => {
                        Some(DiscardedSequence::Ss3)
                    }
                    DiscardedSequence::PasteStart(2) if *byte == b'M' => {
                        Some(DiscardedSequence::X10Mouse(3))
                    }
                    DiscardedSequence::PasteStart(2) if *byte == b'[' => {
                        Some(DiscardedSequence::Csi)
                    }
                    DiscardedSequence::PasteStart(matched)
                        if matched >= 2 && !(0x40..=0x7e).contains(byte) =>
                    {
                        Some(DiscardedSequence::Csi)
                    }
                    DiscardedSequence::PasteStart(_) => None,
                    DiscardedSequence::PasteBody(matched)
                        if *byte == BRACKETED_PASTE_END[matched] =>
                    {
                        if matched + 1 == BRACKETED_PASTE_END.len() {
                            None
                        } else {
                            Some(DiscardedSequence::PasteBody(matched + 1))
                        }
                    }
                    DiscardedSequence::PasteBody(_) if *byte == BRACKETED_PASTE_END[0] => {
                        Some(DiscardedSequence::PasteBody(1))
                    }
                    DiscardedSequence::PasteBody(_) => Some(DiscardedSequence::PasteBody(0)),
                    DiscardedSequence::OscBody | DiscardedSequence::OscEscape
                        if *byte == b'\x07' =>
                    {
                        None
                    }
                    DiscardedSequence::OscEscape if *byte == b'\\' => None,
                    DiscardedSequence::OscBody | DiscardedSequence::OscEscape
                        if *byte == b'\x1b' =>
                    {
                        Some(DiscardedSequence::OscEscape)
                    }
                    DiscardedSequence::OscBody | DiscardedSequence::OscEscape => {
                        Some(DiscardedSequence::OscBody)
                    }
                    DiscardedSequence::Csi | DiscardedSequence::Ss3 if *byte == b'\x1b' => {
                        Some(DiscardedSequence::PasteStart(1))
                    }
                    DiscardedSequence::Csi | DiscardedSequence::Ss3
                        if (0x40..=0x7e).contains(byte) =>
                    {
                        None
                    }
                    DiscardedSequence::Csi => Some(DiscardedSequence::Csi),
                    DiscardedSequence::X10Mouse(remaining) if remaining > 1 => {
                        Some(DiscardedSequence::X10Mouse(remaining - 1))
                    }
                    DiscardedSequence::X10Mouse(_) => None,
                    DiscardedSequence::Ss3 => Some(DiscardedSequence::Ss3),
                };
                continue;
            }
            let more = idx + 1 < buffer.len() || more;

            self.interrupt_pending_reply(*byte);

            // A second Escape starts another input sequence. Emit the first one
            // without consuming the prefix of the next report.
            if self.buffer.as_slice() == b"\x1b" && *byte == b'\x1b' {
                self.internal_events
                    .push_back(InternalEvent::Event(Event::Key(
                        crate::event::KeyCode::Esc.into(),
                    )));
                self.buffer.clear();
            }
            if crate::event::sys::unix::parse::interrupted_cell_size_report(&self.buffer, *byte) {
                self.buffer.clear();
            }
            self.buffer.push(*byte);

            match parse_event(&self.buffer, more) {
                Ok(Some(ie)) => {
                    #[cfg(feature = "event-stream")]
                    if matches!(ie, InternalEvent::ColorSchemeReporting(_)) {
                        self.color_queries.finish();
                    }
                    if let InternalEvent::OscColor { slot, .. } = &ie {
                        self.startup_colors.finish(*slot);
                    }
                    self.internal_events.push_back(ie);
                    self.buffer.clear();
                }
                Ok(None) => {
                    let completed_osc = self.buffer.starts_with(b"\x1b]")
                        && (*byte == b'\x07'
                            || (*byte == b'\\'
                                && self.buffer.get(self.buffer.len().saturating_sub(2))
                                    == Some(&b'\x1b')));
                    let completed_csi = self.buffer.len() > 2
                        && self.buffer.starts_with(b"\x1b[")
                        && (0x40..=0x7e).contains(byte)
                        && !self.buffer.starts_with(BRACKETED_PASTE_START)
                        && !self.buffer.starts_with(b"\x1b[[")
                        && !self.buffer.starts_with(b"\x1b[M");
                    if completed_osc || completed_csi {
                        self.buffer.clear();
                    }
                }
                Err(_) => {
                    // Event can't be parsed (not enough parameters, parameter is not a number, ...).
                    // Clear the buffer and continue with another sequence.
                    self.buffer.clear();
                }
            }
        }
    }
}

impl Iterator for Parser {
    type Item = InternalEvent;

    fn next(&mut self) -> Option<Self::Item> {
        let event = self.internal_events.pop_front()?;
        #[cfg(feature = "event-stream")]
        if crate::event::read::is_cell_size_report(&event) {
            self.cell_query = pending_escape::CellSizeQuery::default();
        }
        Some(event)
    }
}

#[cfg(test)]
#[path = "sgr_mouse_tests.rs"]
mod sgr_mouse_tests;

#[cfg(test)]
#[path = "../secondary_device_attributes_tests.rs"]
mod secondary_device_attributes_tests;

#[cfg(test)]
#[path = "../cell_size_tests.rs"]
mod cell_size_tests;

#[cfg(test)]
mod tests {
    use super::{Duration, Instant, Parser, UnixInternalEventSource};
    use crate::event::{Event, InputDiscardStatus, InternalEvent, KeyCode, source::EventSource};
    use crate::terminal::sys::file_descriptor::FileDesc;
    use std::{io::Write, os::unix::net::UnixStream};

    pub(super) fn source_with_input() -> (UnixInternalEventSource, UnixStream) {
        let (reader, writer) = UnixStream::pair().unwrap();
        #[cfg(feature = "libc")]
        let reader = {
            use std::os::fd::IntoRawFd;
            FileDesc::new(reader.into_raw_fd(), true)
        };
        #[cfg(not(feature = "libc"))]
        let reader = FileDesc::Owned(reader.into());
        (
            UnixInternalEventSource::from_file_descriptor(reader).unwrap(),
            writer,
        )
    }

    #[cfg(feature = "event-stream")]
    #[test]
    fn handoff_preserves_both_readiness_orders() {
        let tty = super::TTY_TOKEN;
        let wake = super::WAKE_TOKEN;
        for order in [[wake, tty], [tty, wake]] {
            let (mut source, mut writer) = source_with_input();
            source.buffer_input(b"\x1b[?", &mut Default::default());
            source.discard_buffered_input();
            assert!(!source.can_query());
            writer.write_all(b"7u\x1b[3;4R").unwrap();
            // kqueue can deliver either order in a single edge-triggered batch.
            source
                .poll
                .poll(&mut source.events, Some(Duration::ZERO))
                .unwrap();
            source.pending_events.extend(order);
            for token in order {
                let result = source.try_read(Some(Duration::ZERO));
                if token == wake {
                    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
                } else {
                    assert_eq!(result.unwrap(), Some(InternalEvent::CursorPosition(3, 2)));
                }
            }
            assert!(source.can_query());
        }
    }

    #[cfg(all(feature = "event-stream", feature = "bracketed-paste"))]
    #[test]
    fn query_waits_for_paste_and_escape_boundaries() {
        let (mut source, mut writer) = source_with_input();
        assert!(source.can_query());
        writer.write_all(b"\x1b[?997;2n\x1b[200~draft").unwrap();
        assert!(!source.can_query());
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::ColorSchemeChanged)
        );
        assert!(!source.can_query());
        writer.write_all(b"\x1b[201~\x1b").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Paste("draft".into())))
        );
        assert!(!source.can_query());
        writer.write_all(b"\x1b[?2031;2$y").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
        // A reply queued behind the key belongs to an earlier query.
        assert!(!source.can_query());
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::ColorSchemeReporting(2))
        );
        assert!(source.can_query());
    }

    #[test]
    fn live_mouse_report_survives_split_reads() {
        let report = b"\x1b[<64;125;28M";
        for split in 1..report.len() {
            let (mut source, mut writer) = source_with_input();
            writer.write_all(&report[..split]).unwrap();
            assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
            writer.write_all(&report[split..]).unwrap();
            assert_eq!(
                source.try_read(Some(Duration::ZERO)).unwrap(),
                Some(InternalEvent::Event(Event::Mouse(
                    crate::event::MouseEvent {
                        kind: crate::event::MouseEventKind::ScrollUp,
                        column: 124,
                        row: 27,
                        modifiers: crate::event::KeyModifiers::NONE,
                    }
                )))
            );
            assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
        }
    }

    #[test]
    fn escape_followed_by_mouse_report_preserves_both_events() {
        let (mut source, mut writer) = source_with_input();
        writer.write_all(b"\x1b").unwrap();
        assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
        writer.write_all(b"\x1b[<64;125;28M").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Mouse(
                crate::event::MouseEvent {
                    kind: crate::event::MouseEventKind::ScrollUp,
                    column: 124,
                    row: 27,
                    modifiers: crate::event::KeyModifiers::NONE,
                }
            )))
        );
    }

    #[test]
    fn externally_buffered_escape_remains_available_for_its_continuation() {
        let mut parser = Parser::default();
        parser.buffer_external_input(b"\x1b");
        assert_eq!(parser.next(), None);

        parser.advance(b"[A", false);
        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Up.into())))
        );
    }

    #[test]
    fn standalone_buffered_escape_is_emitted_after_its_ambiguity_window() {
        let mut parser = Parser::default();
        parser.buffer_external_input(b"\x1b");
        assert_eq!(parser.finish_pending_escape(), None);

        parser.pending_escape_deadline = Some(Instant::now());
        assert_eq!(
            parser.finish_pending_escape(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
    }

    #[test]
    fn discarded_escape_suppresses_a_delayed_modifier_suffix() {
        for suffix in *b"y1" {
            let mut parser = Parser::default();
            parser.buffer_external_input(b"\x1b");
            parser.pending_escape_deadline = Some(Instant::now());

            assert_eq!(
                parser.discard_buffered_input(),
                InputDiscardStatus::BracketedPasteInProgress
            );
            assert_eq!(parser.finish_pending_escape(), None);
            parser.advance(std::slice::from_ref(&suffix), false);

            assert_eq!(parser.next(), None);
            assert_eq!(
                parser.discard_buffered_input(),
                InputDiscardStatus::Complete
            );
        }
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn discarded_bracketed_paste_suppresses_delayed_input_until_its_end() {
        let mut parser = Parser::default();
        parser.advance(b"\x1b[200~unfinished", true);
        assert_eq!(parser.next(), None);

        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::BracketedPasteInProgress
        );
        parser.advance(b"1y\r\x1b[20", true);
        assert_eq!(parser.next(), None);
        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::BracketedPasteInProgress
        );
        parser.advance(b"1~n", false);
        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
        );
        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::Complete
        );
    }

    #[test]
    fn discarded_partial_paste_marker_preserves_its_remaining_boundary() {
        let mut parser = Parser::default();
        parser.advance(b"\x1b[2", true);

        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::BracketedPasteInProgress
        );
        parser.advance(b"00~1y\r\x1b[201~n", false);

        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
        );
    }

    #[test]
    fn discarded_partial_mouse_sequence_preserves_all_remaining_payload_bytes() {
        for sequence in [b"\x1b[M @y".as_slice(), b"\x1b[M\x1b@y".as_slice()] {
            for boundary in 1..sequence.len() {
                let mut parser = Parser::default();
                parser.advance(&sequence[..boundary], true);
                assert_ne!(
                    parser.discard_buffered_input(),
                    InputDiscardStatus::Complete
                );

                let remainder = &sequence[boundary..];
                for (index, byte) in remainder.iter().enumerate() {
                    parser.advance(std::slice::from_ref(byte), false);
                    assert_eq!(parser.next(), None);
                    assert_eq!(
                        parser.discard_buffered_input() == InputDiscardStatus::Complete,
                        index + 1 == remainder.len(),
                    );
                }

                parser.advance(b"n", false);
                assert_eq!(
                    parser.next(),
                    Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
                );
            }
        }
    }

    #[test]
    fn completed_unsupported_control_sequences_do_not_remain_buffered() {
        for sequence in [
            b"\x1b]52;c;ignored\x07".as_slice(),
            b"\x1b]52;c;ignored\x1b\\".as_slice(),
            b"\x1b[?1h".as_slice(),
            b"\x1b[?1;2$y".as_slice(),
        ] {
            let mut parser = Parser::default();
            for byte in sequence {
                parser.advance(std::slice::from_ref(byte), true);
            }
            assert!(parser.buffer.is_empty());
            assert_eq!(
                parser.discard_buffered_input(),
                InputDiscardStatus::Complete
            );
            parser.advance(b"n", false);

            assert_eq!(
                parser.next(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
            );
        }
    }

    #[test]
    fn completed_control_sequence_preserves_a_following_incomplete_boundary() {
        for (incomplete, continuation, status) in [
            (
                b"\x1b[2".as_slice(),
                b"00~1y\r\x1b[201~n".as_slice(),
                InputDiscardStatus::BracketedPasteInProgress,
            ),
            (
                b"\x1b]10;unfinished".as_slice(),
                b"1y\r\x07n".as_slice(),
                InputDiscardStatus::ControlSequenceInProgress,
            ),
        ] {
            let mut parser = Parser::default();
            let mut input = b"\x1b]52;c;ignored\x07".to_vec();
            input.extend_from_slice(incomplete);
            parser.advance(&input, true);
            assert_eq!(parser.discard_buffered_input(), status);
            parser.advance(continuation, false);

            assert_eq!(
                parser.next(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
            );
        }
    }

    #[test]
    fn legacy_mouse_and_function_key_sequences_remain_recognized() {
        let mut parser = Parser::default();
        parser.advance(b"\x1b[[A", false);
        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::Key(KeyCode::F(1).into())))
        );

        parser.advance(b"\x1b[M !!", false);
        assert!(matches!(
            parser.next(),
            Some(InternalEvent::Event(Event::Mouse(_)))
        ));
    }

    #[test]
    fn discarded_double_bracket_csi_suppresses_its_delayed_suffix() {
        for (suffix, completion) in [
            (b"[A".as_slice(), b"".as_slice()),
            (b"[B".as_slice(), b"".as_slice()),
            (b"[C".as_slice(), b"".as_slice()),
            (b"[D".as_slice(), b"".as_slice()),
            (b"[E".as_slice(), b"".as_slice()),
            (b"[y".as_slice(), b"".as_slice()),
            (b"[1".as_slice(), b"A".as_slice()),
            (b"[1y".as_slice(), b"".as_slice()),
        ] {
            let mut sequence = b"\x1b[".to_vec();
            sequence.extend_from_slice(suffix);
            for boundary in 1..sequence.len().min(4) {
                let mut parser = Parser::default();
                parser.advance(&sequence[..boundary], true);
                assert_ne!(
                    parser.discard_buffered_input(),
                    InputDiscardStatus::Complete
                );

                parser.advance(&sequence[boundary..], true);
                assert_eq!(parser.next(), None);
                if !completion.is_empty() {
                    assert_eq!(
                        parser.discard_buffered_input(),
                        InputDiscardStatus::ControlSequenceInProgress
                    );
                    parser.advance(completion, true);
                }
                assert_eq!(
                    parser.discard_buffered_input(),
                    InputDiscardStatus::Complete
                );

                parser.advance(b"n", false);
                assert_eq!(
                    parser.next(),
                    Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
                );
            }
        }
    }

    #[test]
    fn discarded_osc_suppresses_delayed_input_until_its_terminator() {
        for terminator in [b"\x07".as_slice(), b"\x1b\\".as_slice()] {
            let mut parser = Parser::default();
            parser.advance(b"\x1b]10;unfinished", true);
            assert_eq!(
                parser.discard_buffered_input(),
                InputDiscardStatus::ControlSequenceInProgress
            );

            parser.advance(b"1y\r", true);
            assert!(parser.buffer.is_empty());
            assert_eq!(parser.next(), None);
            for byte in terminator {
                parser.advance(std::slice::from_ref(byte), true);
            }
            parser.advance(b"n", false);

            assert_eq!(
                parser.next(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
            );
            assert_eq!(
                parser.discard_buffered_input(),
                InputDiscardStatus::Complete
            );
        }
    }

    #[test]
    fn discarded_control_sequences_suppress_delayed_input_until_the_final_byte() {
        for prefix in [b"\x1b[?".as_slice(), b"\x1bO".as_slice()] {
            let mut parser = Parser::default();
            parser.advance(prefix, true);
            assert_eq!(
                parser.discard_buffered_input(),
                InputDiscardStatus::ControlSequenceInProgress
            );

            parser.advance(b"1\r", true);
            assert!(parser.buffer.is_empty());
            assert_eq!(parser.next(), None);
            parser.advance(b"An", false);

            assert_eq!(
                parser.next(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
            );
        }
    }

    #[test]
    fn ambiguous_paste_prefix_remains_quarantined_as_a_control_sequence() {
        let mut parser = Parser::default();
        parser.advance(b"\x1b[2", true);
        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::BracketedPasteInProgress
        );

        parser.advance(b"1\r", true);
        assert_eq!(parser.next(), None);
        assert_eq!(
            parser.discard_buffered_input(),
            InputDiscardStatus::ControlSequenceInProgress
        );
        parser.advance(b"~n", false);

        assert_eq!(
            parser.next(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
        );
    }

    #[test]
    fn discarded_sequences_preserve_a_buffered_terminator_prefix() {
        for (prefix, suffix, status) in [
            (
                b"\x1b]10;unfinished\x1b".as_slice(),
                b"\\n".as_slice(),
                InputDiscardStatus::ControlSequenceInProgress,
            ),
            (
                b"\x1b[200~unfinished\x1b[20".as_slice(),
                b"1~n".as_slice(),
                InputDiscardStatus::BracketedPasteInProgress,
            ),
        ] {
            let mut parser = Parser::default();
            parser.advance(prefix, true);
            assert_eq!(parser.discard_buffered_input(), status);
            parser.advance(suffix, false);

            assert_eq!(
                parser.next(),
                Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
            );
        }
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn discarded_paste_uses_constant_buffer_space() {
        let mut parser = Parser::default();
        parser.advance(b"\x1b[200~", true);
        parser.discard_buffered_input();

        parser.advance(&[b'y'; 1_024], true);

        assert!(parser.buffer.is_empty());
        assert_eq!(parser.next(), None);
    }

    #[test]
    fn expired_buffered_escape_reads_already_available_continuation_first() {
        let (mut source, mut writer) = source_with_input();
        source.parser.buffer_external_input(b"\x1b");
        source.parser.pending_escape_deadline = Some(Instant::now());
        writer.write_all(b"[A").unwrap();

        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Up.into())))
        );
    }

    #[test]
    fn discard_keeps_decoded_cell_report_but_removes_keys() {
        let (mut source, _writer) = source_with_input();
        source.parser.advance(b"y\x1b[6;20;10tn", false);
        assert_eq!(
            source.discard_buffered_input(),
            InputDiscardStatus::Complete
        );
        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::CellSize(10, 20)))
        );
        assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
    }

    #[test]
    fn expired_buffered_escape_remains_usable_without_a_continuation() {
        let (mut source, _writer) = source_with_input();
        source.parser.buffer_external_input(b"\x1b");
        source.parser.pending_escape_deadline = Some(Instant::now());

        assert_eq!(
            source.try_read(Some(Duration::ZERO)).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Esc.into())))
        );
        assert_eq!(
            source.discard_buffered_input(),
            InputDiscardStatus::Complete
        );
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn discarded_paste_respects_poll_timeout_on_a_blocking_descriptor() {
        let (mut source, mut writer) = source_with_input();
        source.parser.advance(b"\x1b[200~", true);
        assert_eq!(
            source.discard_buffered_input(),
            InputDiscardStatus::BracketedPasteInProgress
        );

        writer.write_all(b"1y\r").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(25))).unwrap(),
            None
        );
        assert_eq!(
            source.discard_buffered_input(),
            InputDiscardStatus::BracketedPasteInProgress
        );

        writer.write_all(b"\x1b[201~").unwrap();
        assert_eq!(
            source.try_read(Some(Duration::from_millis(25))).unwrap(),
            None
        );
        assert_eq!(
            source.discard_buffered_input(),
            InputDiscardStatus::Complete
        );
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn discarded_paste_drains_input_larger_than_the_read_buffer() {
        let (mut source, mut writer) = source_with_input();
        source.parser.advance(b"\x1b[200~", true);
        source.discard_buffered_input();
        let mut input = vec![b'y'; super::TTY_BUFFER_SIZE * 2 + 1];
        input.extend_from_slice(b"\x1b[201~n");
        writer.write_all(&input).unwrap();

        assert_eq!(
            source.try_read(Some(Duration::from_millis(100))).unwrap(),
            Some(InternalEvent::Event(Event::Key(KeyCode::Char('n').into())))
        );
    }

    #[cfg(feature = "bracketed-paste")]
    #[test]
    fn continuously_readable_discarded_paste_respects_poll_deadline() {
        let (mut source, mut writer) = source_with_input();
        source.parser.advance(b"\x1b[200~", true);
        assert_eq!(
            source.discard_buffered_input(),
            InputDiscardStatus::BracketedPasteInProgress
        );

        // Keep the socket readable across two expired polls without racing a writer.
        let paste = [b'y'; super::TTY_BUFFER_SIZE * 3];
        writer.write_all(&paste).unwrap();
        let mut remaining = paste.len() as u64;
        for _ in 0..2 {
            assert_eq!(source.try_read(Some(Duration::ZERO)).unwrap(), None);
            assert!(source.pending_events.contains(&super::TTY_TOKEN));
            assert_eq!(
                source.discard_buffered_input(),
                InputDiscardStatus::BracketedPasteInProgress
            );
            let unread = super::super::unread_bytes(&source.tty_fd).unwrap();
            assert!(unread > 0 && unread < remaining);
            remaining = unread;
        }
    }
}

#[cfg(all(test, feature = "event-stream"))]
#[path = "mio_readiness_tests.rs"]
mod readiness_tests;
