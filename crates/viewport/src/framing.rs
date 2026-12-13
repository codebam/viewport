// SPDX-License-Identifier: GPL-3.0-or-later
//
// Message framing on the IPC control socket. Ports handle_client_event() in
// src/ipc.c:1514.
//
// Split out from the socket itself so the framing rules — which are the part
// with the sharp edges — can be tested without a file descriptor.

/// The point at which a client that never sends a newline is disconnected
/// rather than allowed to grow the compositor's heap without bound
/// (`src/ipc.c:1552`).
///
/// This bounds one message body, not the accumulator: the newline that
/// terminates a message is not part of it, so a `MAX_PENDING`-byte message
/// arrives as `MAX_PENDING + 1` bytes. See [`Framer::push`].
pub const MAX_PENDING: usize = 1 << 20;

/// Accumulates bytes from one client and yields complete lines.
#[derive(Debug, Default)]
pub struct Framer {
    buf: Vec<u8>,
    /// How much of the front of `buf` has already been looked at and found to
    /// hold no newline. A message larger than one read arrives in pieces, and
    /// without this every piece re-scanned the whole prefix, which is
    /// quadratic in the message size — a 1 MiB `shell.overlay` in 4 KiB reads
    /// cost on the order of a hundred million byte comparisons.
    scanned: usize,
}

/// What the caller should do after feeding a chunk.
#[derive(Debug, PartialEq, Eq)]
pub enum Framed {
    /// Zero or more complete messages. Empty lines are not included: the C
    /// build skips them with `if (i > start)` rather than dispatching an empty
    /// string into the parser.
    Messages(Vec<Vec<u8>>),
    /// The client overran the accumulator and must be disconnected. Any
    /// messages completed in the same chunk are discarded with it, as they are
    /// in the C build.
    Overrun,
}

impl Framer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes held back waiting for a newline.
    ///
    /// Only the tests read this — it is how they check that a partial line is
    /// actually being kept rather than dropped — but that is a real reader.
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Framed {
        // The cap is on the length of a message body, so the newline that ends
        // one does not count against it. Measuring the buffer after the
        // append instead charged the terminator to the message and refused a
        // legal `MAX_PENDING`-byte frame by one byte — the client that sent it
        // was disconnected rather than dispatched.
        //
        // Counted here, before anything is buffered, so an over-cap chunk
        // leaves the accumulator where it was: nothing is retained for a
        // message that can never be delivered.
        let mut line = self.buf.len();
        for &byte in chunk {
            if byte == b'\n' {
                // Terminator: the line it ends is complete, and the next byte
                // starts a new one.
                line = 0;
            } else {
                line += 1;
                if line > MAX_PENDING {
                    return Framed::Overrun;
                }
            }
        }
        self.buf.extend_from_slice(chunk);

        let mut messages = Vec::new();
        let mut start = 0;
        for i in self.scanned..self.buf.len() {
            if self.buf[i] != b'\n' {
                continue;
            }
            if i > start {
                messages.push(self.buf[start..i].to_vec());
            }
            start = i + 1;
        }
        if start > 0 {
            self.buf.drain(..start);
        }
        // Everything left in the buffer was just looked at, whether or not a
        // newline was found; the next chunk only has to scan what it adds.
        self.scanned = self.buf.len();

        Framed::Messages(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(framed: Framed) -> Vec<Vec<u8>> {
        match framed {
            Framed::Messages(m) => m,
            Framed::Overrun => panic!("unexpected overrun"),
        }
    }

    #[test]
    fn one_line_is_one_message() {
        let mut framer = Framer::new();
        assert_eq!(messages(framer.push(b"{\"type\":\"quit\"}\n")).len(), 1);
        assert_eq!(framer.pending(), 0);
    }

    #[test]
    fn a_partial_line_is_held_until_its_newline() {
        let mut framer = Framer::new();
        assert!(messages(framer.push(b"{\"type\":")).is_empty());
        assert_eq!(framer.pending(), 8);

        let done = messages(framer.push(b"\"quit\"}\n"));
        assert_eq!(done, vec![b"{\"type\":\"quit\"}".to_vec()]);
        assert_eq!(framer.pending(), 0);
    }

    #[test]
    fn several_lines_in_one_chunk_all_dispatch() {
        let mut framer = Framer::new();
        let done = messages(framer.push(b"a\nbb\nccc\n"));
        assert_eq!(done, vec![b"a".to_vec(), b"bb".to_vec(), b"ccc".to_vec()]);
    }

    #[test]
    fn empty_lines_are_skipped_not_dispatched() {
        // An empty string would reach the JSON parser and come back as a
        // malformed-message error the shell never caused.
        let mut framer = Framer::new();
        assert!(messages(framer.push(b"\n\n\n")).is_empty());
        assert_eq!(framer.pending(), 0);

        let done = messages(framer.push(b"\na\n\n"));
        assert_eq!(done, vec![b"a".to_vec()]);
    }

    #[test]
    fn a_trailing_partial_survives_the_lines_before_it() {
        let mut framer = Framer::new();
        let done = messages(framer.push(b"first\nsecond\nthi"));
        assert_eq!(done, vec![b"first".to_vec(), b"second".to_vec()]);
        assert_eq!(framer.pending(), 3);
    }

    #[test]
    fn a_message_split_across_many_chunks_is_assembled_once() {
        // The path the scan offset exists for. The bytes before the offset are
        // known to hold no newline, so only the new chunk is walked; the
        // message must still come back whole, once, when its newline arrives.
        let body = vec![b'x'; 64 * 1024];
        let mut framer = Framer::new();
        for piece in body.chunks(4096) {
            assert!(messages(framer.push(piece)).is_empty());
        }
        assert_eq!(framer.pending(), body.len());

        let done = messages(framer.push(b"\n"));
        assert_eq!(done, vec![body]);
        assert_eq!(framer.pending(), 0);
    }

    #[test]
    fn the_cap_is_a_message_length_so_its_newline_still_fits() {
        // The largest legal message is `MAX_PENDING` bytes, and it reaches the
        // framer as `MAX_PENDING` bytes of body plus the newline that ends it.
        // Charging that newline to the cap cut the message off by one byte and
        // had the client killed for sending it.
        let body = vec![b'x'; MAX_PENDING];
        let mut framer = Framer::new();
        for piece in body.chunks(4096) {
            assert!(messages(framer.push(piece)).is_empty());
        }
        assert_eq!(framer.pending(), MAX_PENDING);

        let done = messages(framer.push(b"\n"));
        assert_eq!(done, vec![body]);
        assert_eq!(framer.pending(), 0);
    }

    #[test]
    fn the_terminator_allowance_is_the_newline_and_nothing_more() {
        // One byte past the cap is still refused when it arrives with the
        // newline attached: only the terminator is free, not the slack.
        let mut framer = Framer::new();
        let mut over = vec![b'x'; MAX_PENDING + 1];
        over.push(b'\n');
        assert_eq!(framer.push(&over), Framed::Overrun);
        assert_eq!(framer.pending(), 0, "the oversized payload was buffered");
    }

    #[test]
    fn a_full_line_frees_the_next_line_from_the_cap() {
        // The count restarts at each newline, so a message at the cap followed
        // in the same read by another one is judged per line, not as a total.
        let body = vec![b'x'; MAX_PENDING];
        let mut chunk = body.clone();
        chunk.extend_from_slice(b"\nshort\n");
        let mut framer = Framer::new();
        let done = messages(framer.push(&chunk));
        assert_eq!(done, vec![body, b"short".to_vec()]);
        assert_eq!(framer.pending(), 0);
    }

    #[test]
    fn a_client_that_never_sends_a_newline_is_cut_off() {
        let mut framer = Framer::new();
        let chunk = vec![b'x'; 4096];
        loop {
            match framer.push(&chunk) {
                Framed::Overrun => break,
                Framed::Messages(m) => assert!(m.is_empty()),
            }
            assert!(
                framer.pending() <= MAX_PENDING,
                "accumulator grew past the cap"
            );
        }
    }
}
