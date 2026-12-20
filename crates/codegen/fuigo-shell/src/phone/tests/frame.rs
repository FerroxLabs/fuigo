use super::*;

#[test]
fn five_mib_image_message_round_trips() {
    let image = vec![2; 5 * 1024 * 1024];
    use base64::Engine as _;
    let data = base64::engine::general_purpose::STANDARD.encode(image);
    let bytes = serde_json::to_vec(
        &serde_json::json!({"op":"prompt", "images":[{"mime":"image/png","data":data}]}),
    )
    .unwrap();
    let mut sender = Fragmenter::default();
    let mut receiver = Reassembler::default();
    let now = Instant::now();
    for piece in sender.message(&bytes).unwrap() {
        if let Some(message) = receiver.chunk(now, &piece).unwrap() {
            assert!(message == bytes);
            return;
        }
    }
    panic!("message was incomplete");
}

fn piece(id: u32, index: u16, last: bool, len: usize) -> Vec<u8> {
    let mut piece = id.to_be_bytes().to_vec();
    piece.extend(index.to_be_bytes());
    piece.push(u8::from(last));
    piece.resize(len + 7, b'x');
    piece
}

#[test]
fn out_of_order_discards_only_its_id() {
    let mut receiver = Reassembler::default();
    let now = Instant::now();
    assert!(
        receiver
            .chunk(now, &piece(0, 0, false, CHUNK_BYTES))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        receiver.chunk(now, &piece(0, 2, true, 1)),
        Err(FrameError::TooLarge)
    );
    assert!(
        receiver
            .chunk(now, &piece(0, 1, true, 1))
            .unwrap()
            .is_none()
    );
    assert!(
        receiver
            .chunk(now, &piece(1, 0, true, 1))
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_third_interleaved_message_is_dropped() {
    let mut receiver = Reassembler::default();
    let now = Instant::now();
    for id in 0..2 {
        assert!(
            receiver
                .chunk(now, &piece(id, 0, false, CHUNK_BYTES))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        receiver.chunk(now, &piece(2, 0, true, 1)),
        Err(FrameError::TooLarge)
    );
    for id in 0..2 {
        assert!(
            receiver
                .chunk(now, &piece(id, 1, true, 1))
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn a_message_over_eight_mib_is_dropped() {
    let mut receiver = Reassembler::default();
    let now = Instant::now();
    let count = MAX_MESSAGE / CHUNK_BYTES;
    for index in 0..count {
        receiver
            .chunk(now, &piece(0, index as u16, false, CHUNK_BYTES))
            .unwrap();
    }
    let rest = MAX_MESSAGE % CHUNK_BYTES;
    assert_eq!(
        receiver.chunk(now, &piece(0, count as u16, true, rest + 1)),
        Err(FrameError::TooLarge)
    );
    assert!(receiver.partial.is_empty());
}

#[test]
fn expired_fragments_and_closed_tunnels_release_buffers() {
    let mut receiver = Reassembler::default();
    let now = Instant::now();
    receiver
        .chunk(now, &piece(0, 0, false, CHUNK_BYTES))
        .unwrap();
    assert_eq!(receiver.expire(now + DEADLINE), 1);
    assert!(receiver.partial.is_empty());
    assert!(
        receiver
            .chunk(now + DEADLINE, &piece(0, 1, true, 1))
            .unwrap()
            .is_none()
    );
    receiver
        .chunk(now + DEADLINE, &piece(1, 0, false, CHUNK_BYTES))
        .unwrap();
    drop(receiver);
    let mut next = Reassembler::default();
    assert!(next.chunk(now, &piece(0, 0, true, 1)).unwrap().is_some());
}

#[test]
fn a_capped_reassembler_refuses_before_the_buffer_grows() {
    // The peer exchange's outer object is at most 65,600 bytes (W-XPEER §3.2): two chunks.
    let cap = 65_600;
    let mut sender = Fragmenter::default();
    let mut receiver = Reassembler::capped(cap);
    let now = Instant::now();
    let fits = vec![b'a'; cap];
    let pieces = sender.message(&fits).unwrap();
    assert_eq!(pieces.len(), 2);
    assert!(receiver.chunk(now, &pieces[0]).unwrap().is_none());
    assert_eq!(receiver.chunk(now, &pieces[1]).unwrap().unwrap(), fits);
    let over = sender.message(&vec![b'b'; cap + 1]).unwrap();
    assert!(receiver.chunk(now, &over[0]).unwrap().is_none());
    assert_eq!(receiver.chunk(now, &over[1]), Err(FrameError::TooLarge));
    assert!(receiver.partial.is_empty());
    // The next message still goes through, and the default stays the outer 8 MiB.
    let next = sender.message(b"{}").unwrap();
    assert_eq!(receiver.chunk(now, &next[0]).unwrap().unwrap(), b"{}");
    assert_eq!(Reassembler::default().cap, MAX_MESSAGE);
    assert_eq!(Reassembler::capped(usize::MAX).cap, MAX_MESSAGE);
}
