//! enc-kit composition suite (Part 4 / E-5): the encoding standard's two
//! crates, exact-pinned. Round-trips a realistic SBE-shaped frame
//! (header, group dimensions, varData) through both byte orders, and
//! pins the hostile-buffer contract on released artifacts.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]
#![allow(clippy::unwrap_used)]

use enc_fixed::{read_u32, write_u32, Endianness};
use enc_sbe::{GroupDimensions, SbeHeader, HEADER_LEN};

/// A realistic frame: header, group dims, two u32 prices, one varData.
#[test]
fn sbe_frame_roundtrip_both_orders() {
    for e in [Endianness::Little, Endianness::Big] {
        let header = SbeHeader {
            block_length: 8,
            template_id: 42,
            schema_id: 0x574B,
            version: 1,
        };
        let dims = GroupDimensions {
            block_length: 8,
            num_in_group: 2,
        };
        let mut frame = vec![0u8; HEADER_LEN + 4 + 8 + 1 + 3];
        header.encode(&mut frame, 0, e).expect("header fits");
        dims.encode(&mut frame, HEADER_LEN, e).expect("dims fit");
        // two price lanes inside the group body
        write_u32(&mut frame, HEADER_LEN + 4, 1_234_567, e).expect("lane 0");
        write_u32(&mut frame, HEADER_LEN + 8, 7_654_321, e).expect("lane 1");
        // varData tail: one-byte length prefix + payload
        let vd_off = HEADER_LEN + 12;
        frame[vd_off] = 3;
        frame[vd_off + 1..=vd_off + 3].copy_from_slice(b"xyz");

        let got = SbeHeader::decode(&frame, 0, e).expect("header decodes");
        assert_eq!(got, header);
        let dims_got = GroupDimensions::decode(&frame, HEADER_LEN, e).expect("dims decode");
        assert_eq!(dims_got, dims);
        assert_eq!(read_u32(&frame, HEADER_LEN + 4, e), Some(1_234_567));
        assert_eq!(read_u32(&frame, HEADER_LEN + 8, e), Some(7_654_321));
        let vd = enc_sbe::var_data_payload(&frame, vd_off).expect("varData decodes");
        assert_eq!(vd.payload, b"xyz");
    }
}

/// The two byte orders disagree on the same frame: per-call endianness
/// is load-bearing end to end (a frame written LE decodes differently
/// under BE, never identically).
#[test]
fn frame_byte_order_is_load_bearing() {
    let mut frame = vec![0u8; HEADER_LEN];
    let header = SbeHeader {
        block_length: 0x0102,
        template_id: 0x0304,
        schema_id: 0x574B,
        version: 1,
    };
    header
        .encode(&mut frame, 0, Endianness::Little)
        .expect("fits");
    let as_be = SbeHeader::decode(&frame, 0, Endianness::Big).expect("decodes");
    assert_ne!(as_be.block_length, header.block_length);
    assert_ne!(as_be.template_id, header.template_id);
}

/// The hostile-buffer contract on released artifacts: every decode
/// refusal is `None`, never a panic, and refused writes change nothing.
#[test]
fn hostile_frames_are_none_not_panics() {
    let frame = [0u8; HEADER_LEN - 1];
    assert_eq!(SbeHeader::decode(&frame, 0, Endianness::Little), None);
    let tiny = [7u8];
    assert_eq!(enc_sbe::var_data_payload(&tiny, 0), None);
    let mut one = [0u8; 1];
    assert_eq!(write_u32(&mut one, 0, 5, Endianness::Big), None);
    assert_eq!(one, [0u8; 1], "failed write untouched");
}

/// pipe-handoff: the bounded handoff with type-level slow-side
/// contracts, exact-pinned. Drop-oldest keeps the newest window under
/// overload; yield-backpressure never loses a value.
#[test]
fn pipe_handoff_bounded_contracts() {
    // drop-oldest: 2 slots, 5 offers -> newest 2 survive
    let (tx, rx) = pipe_handoff::Handoff::<u64, 2, pipe_handoff::DropOldest>::new().split();
    for v in 0..5u64 {
        assert_eq!(tx.offer(v), None, "drop-oldest accepts");
    }
    assert_eq!(rx.try_pop(), Some(3), "oldest survivor");
    assert_eq!(rx.try_pop(), Some(4), "newest");
    assert_eq!(rx.try_pop(), None);

    // yield-backpressure: full hands the value back, nothing lost
    let (tx, rx) = pipe_handoff::Handoff::<u64, 2, pipe_handoff::YieldBackpressure>::new().split();
    assert_eq!(tx.offer(10), None);
    assert_eq!(tx.offer(11), None);
    assert_eq!(tx.offer(12), Some(12), "full: hands the value back");
    assert_eq!(rx.try_pop(), Some(10));
    assert_eq!(tx.offer(12), None, "space after the pop");
    assert_eq!(rx.try_pop(), Some(11));
    assert_eq!(rx.try_pop(), Some(12));
}

/// pipe-async: the runtime-portable async half, exact-pinned. The
/// bounded backpressure contract on a single thread: send parks (via
/// Pending) when the channel is full; a close resolves parked recv
/// futures to None; and send-after-close hands the value back.
#[test]
fn pipe_async_bounded_and_close() {
    use pipe_async::AsyncChannel;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    let waker = &Waker::noop();
    let mut cx = Context::from_waker(waker);

    // CAP 2: the third send parks (Pending), the first pop un-parks it
    let channel = AsyncChannel::<u64, 2>::new();
    let send = pin!(channel.send(0));
    assert!(matches!(send.poll(&mut cx), Poll::Ready(Ok(()))));
    let send = pin!(channel.send(1));
    assert!(matches!(send.poll(&mut cx), Poll::Ready(Ok(()))));
    let send = pin!(channel.send(2));
    assert!(matches!(send.poll(&mut cx), Poll::Pending), "full: parks");
    assert_eq!(channel.len(), 2, "the parked send stored nothing");
    let recv = pin!(channel.recv());
    assert!(matches!(recv.poll(&mut cx), Poll::Ready(Some(0))));
    // the parked send from before is a future we dropped - its value 2
    // was dropped with it, which is the documented must_use contract
    let send = pin!(channel.send(2));
    assert!(matches!(send.poll(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(channel.len(), 2);

    // close while values remain: drain first, then None; send fails
    channel.close();
    let recv = pin!(channel.recv());
    assert!(matches!(recv.poll(&mut cx), Poll::Ready(Some(1))));
    let send = pin!(channel.send(99));
    assert!(matches!(send.poll(&mut cx), Poll::Ready(Err(99))));
    let recv = pin!(channel.recv());
    assert!(matches!(recv.poll(&mut cx), Poll::Ready(Some(2))));
    let recv = pin!(channel.recv());
    assert!(matches!(recv.poll(&mut cx), Poll::Ready(None)));
}

/// hash-kit: the streaming-correct map hash and the Gear rolling
/// window, exact-pinned. Split-write equivalence is the correctness
/// contract (hashing fields piecewise == hashing the whole), and the
/// Gear window-locality property is what makes CDC boundaries
/// resynchronize.
#[test]
fn hash_kit_contracts() {
    // split-write equivalence across a boundary-straddling split
    let payload: Vec<u8> = (0..48u8).collect();
    use core::hash::Hasher as _;
    let mut h = hash_fast::FastHasher::new();
    h.write(&payload[..20]);
    h.write(&payload[20..]);
    assert_eq!(
        h.finish(),
        hash_fast::hash64(&payload),
        "streamed == one-shot"
    );

    // determinism across instances
    assert_eq!(hash_fast::hash64(&payload), hash_fast::hash64(&payload));

    // Gear: 64-byte window locality - the fingerprint of a 100-byte
    // stream equals the fingerprint of just its trailing 64 bytes
    let table = hash_gear::GearTable::default_table();
    let stream: Vec<u8> = (0..100u8).collect();
    let mut full = hash_gear::GearHash::new();
    full.push_slice(&table, &stream);
    let mut tail = hash_gear::GearHash::new();
    tail.push_slice(&table, &stream[36..]);
    assert_eq!(full.fp(), tail.fp(), "64-byte window is the whole state");

    // boundary determinism under a mask
    assert_eq!(full.boundary(0xF), full.fp() & 0xF == 0);
}
