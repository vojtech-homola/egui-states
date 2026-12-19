//! Merging the messages of a passive connection's turn into frames.
//!
//! Small self-contained bulk messages can share a frame. The active
//! scheduler's immediate-flush hint has no meaning here. Large messages
//! (including transfer chunks) retain their shared byte allocation.

use std::collections::VecDeque;

use bytes::{Bytes, BytesMut};

use crate::protocol::{FRAME_FLUSH_SIZE, MAX_MSG_COUNT};
use crate::server_core::net::session::MERGE_LIMIT;

/// The frames of a passive batch, preserving protocol order.
pub(crate) fn frames(messages: Vec<(Bytes, bool)>) -> VecDeque<Bytes> {
    if messages.len() == 1 {
        return messages.into_iter().map(|(bytes, _)| bytes).collect();
    }
    let mut frames = VecDeque::new();
    let mut current: Option<(BytesMut, usize)> = None;
    let flush = |current: &mut Option<(BytesMut, usize)>, frames: &mut VecDeque<Bytes>| {
        if let Some((frame, _)) = current.take() {
            frames.push_back(frame.freeze());
        }
    };
    for (message, _) in messages {
        if message.len() > MERGE_LIMIT {
            flush(&mut current, &mut frames);
            frames.push_back(message);
            continue;
        }
        if let Some((frame, count)) = &current
            && (frame.len() >= FRAME_FLUSH_SIZE || *count >= MAX_MSG_COUNT)
        {
            flush(&mut current, &mut frames);
        }
        match &mut current {
            Some((frame, count)) => {
                frame.extend_from_slice(&message);
                *count += 1;
            }
            None => current = Some((BytesMut::from(&message[..]), 1)),
        }
    }
    flush(&mut current, &mut frames);
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(marker: u8, len: usize) -> Bytes {
        Bytes::from(vec![marker; len])
    }

    #[test]
    fn small_bulk_messages_merge_and_large_ones_go_alone() {
        let frames = frames(vec![
            (message(1, 10), false),
            (message(2, 10), false),
            (message(3, MERGE_LIMIT + 1), false),
            (message(4, 5), false),
            (message(5, 5), true),
            (message(6, 5), false),
        ]);
        let lens = frames.iter().map(Bytes::len).collect::<Vec<_>>();
        assert_eq!(lens, [20, MERGE_LIMIT + 1, 15]);
        assert_eq!(&frames[0][..], &[[1; 10], [2; 10]].concat()[..]);
    }

    #[test]
    fn a_frame_ends_at_the_flush_size_or_the_message_count() {
        let count = FRAME_FLUSH_SIZE / MERGE_LIMIT;
        let mut messages = (0..count)
            .map(|_| (message(1, MERGE_LIMIT), false))
            .collect::<Vec<_>>();
        messages.push((message(2, 1), false));
        let sent = frames(messages);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].len(), 1);

        let messages = (0..MAX_MSG_COUNT + 1)
            .map(|index| (message(index as u8, 1), false))
            .collect();
        let sent = frames(messages);
        assert_eq!(
            sent.iter().map(Bytes::len).collect::<Vec<_>>(),
            [MAX_MSG_COUNT, 1]
        );
    }
}
