use std::time::Duration;

use super::super::frame::{
    build_frame_message, build_frame_payload, build_region_frame_message,
    build_region_frame_message_owned, FramePacer, FRAME_HEADER_LEN,
};
use super::super::types::{RdpBitmapFrame, RectRegion};

#[test]
fn build_frame_payload_copies_only_requested_region() {
    let image = vec![
        1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255, 13, 14, 15, 255, 16, 17, 18, 255,
    ];

    let payload = build_frame_payload(3, 2, &image, RectRegion::new(1, 0, 2, 2)).unwrap();

    assert_eq!(payload.width, 3);
    assert_eq!(payload.height, 2);
    assert_eq!(payload.x, 1);
    assert_eq!(payload.y, 0);
    assert_eq!(payload.region_width, 2);
    assert_eq!(payload.region_height, 2);
    assert_eq!(
        payload.rgba,
        vec![4, 5, 6, 255, 7, 8, 9, 255, 13, 14, 15, 255, 16, 17, 18, 255]
    );
}

#[test]
fn build_frame_message_packs_header_and_rgba_bytes() {
    let image = vec![
        1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255, 13, 14, 15, 255, 16, 17, 18, 255,
    ];

    let message = build_frame_message(3, 2, &image, RectRegion::new(1, 0, 2, 2)).unwrap();

    assert_eq!(u16::from_le_bytes([message[0], message[1]]), 3);
    assert_eq!(u16::from_le_bytes([message[2], message[3]]), 2);
    assert_eq!(u16::from_le_bytes([message[4], message[5]]), 1);
    assert_eq!(u16::from_le_bytes([message[6], message[7]]), 0);
    assert_eq!(u16::from_le_bytes([message[8], message[9]]), 2);
    assert_eq!(u16::from_le_bytes([message[10], message[11]]), 2);
    assert_eq!(
        u32::from_le_bytes([message[12], message[13], message[14], message[15]]),
        16
    );
    assert_eq!(
        &message[FRAME_HEADER_LEN..],
        &[4, 5, 6, 255, 7, 8, 9, 255, 13, 14, 15, 255, 16, 17, 18, 255]
    );
}

#[test]
fn build_region_frame_message_packs_decoded_bitmap_region() {
    let frame = RdpBitmapFrame {
        session_id: "rdp-test".to_string(),
        surface_id: 1,
        width: 1280,
        height: 720,
        x: 10,
        y: 20,
        region_width: 2,
        region_height: 1,
        header_prefixed: false,
        rgba: vec![1, 2, 3, 255, 4, 5, 6, 255],
    };

    let message = build_region_frame_message(&frame).unwrap();

    assert_eq!(u16::from_le_bytes([message[0], message[1]]), 1280);
    assert_eq!(u16::from_le_bytes([message[2], message[3]]), 720);
    assert_eq!(u16::from_le_bytes([message[4], message[5]]), 10);
    assert_eq!(u16::from_le_bytes([message[6], message[7]]), 20);
    assert_eq!(u16::from_le_bytes([message[8], message[9]]), 2);
    assert_eq!(u16::from_le_bytes([message[10], message[11]]), 1);
    assert_eq!(
        u32::from_le_bytes([message[12], message[13], message[14], message[15]]),
        8
    );
    assert_eq!(&message[FRAME_HEADER_LEN..], &[1, 2, 3, 255, 4, 5, 6, 255]);
}

#[test]
fn rect_region_union_keeps_combined_dirty_bounds() {
    let a = RectRegion::new(10, 20, 30, 40);
    let b = RectRegion::new(25, 10, 50, 20);

    let union = a.union(b);

    assert_eq!(union.x, 10);
    assert_eq!(union.y, 10);
    assert_eq!(union.width, 65);
    assert_eq!(union.height, 50);
}

#[test]
fn rect_region_union_saturates_oversized_bounds() {
    let a = RectRegion::new(100, 100, u16::MAX, u16::MAX);
    let b = RectRegion::new(0, 0, 1, 1);

    let union = a.union(b);

    assert_eq!(union.x, 0);
    assert_eq!(union.y, 0);
    assert_eq!(union.width, u16::MAX);
    assert_eq!(union.height, u16::MAX);
}

#[test]
fn frame_pacer_sends_first_update_then_coalesces_until_deadline() {
    let start = tokio::time::Instant::now();
    let mut pacer = FramePacer::new(Duration::from_millis(16));

    let first = pacer.queue(RectRegion::new(0, 0, 8, 8), start);

    let first = first.unwrap();
    assert_eq!(first.regions, vec![RectRegion::new(0, 0, 8, 8)]);
    assert_eq!(first.coalesced_updates, 0);
    assert_eq!(pacer.next_deadline(), None);

    let second = pacer.queue(
        RectRegion::new(8, 0, 8, 8),
        start + Duration::from_millis(5),
    );
    let third = pacer.queue(
        RectRegion::new(0, 8, 8, 8),
        start + Duration::from_millis(10),
    );

    assert!(second.is_none());
    assert!(third.is_none());
    assert_eq!(
        pacer.next_deadline(),
        Some(start + Duration::from_millis(16))
    );
    assert!(pacer.flush_due(start + Duration::from_millis(15)).is_none());
    let flushed = pacer.flush_due(start + Duration::from_millis(16)).unwrap();
    assert_eq!(flushed.regions, vec![RectRegion::new(0, 0, 16, 16)]);
    assert_eq!(flushed.coalesced_updates, 2);
    assert_eq!(pacer.next_deadline(), None);
}

#[test]
fn frame_pacer_keeps_distant_dirty_regions_separate() {
    let start = tokio::time::Instant::now();
    let mut pacer = FramePacer::new(Duration::from_millis(16));

    assert!(pacer.queue(RectRegion::new(0, 0, 8, 8), start).is_some());
    assert!(pacer
        .queue(
            RectRegion::new(0, 0, 8, 8),
            start + Duration::from_millis(4),
        )
        .is_none());
    assert!(pacer
        .queue(
            RectRegion::new(300, 200, 12, 12),
            start + Duration::from_millis(8),
        )
        .is_none());

    let flushed = pacer.flush_due(start + Duration::from_millis(16)).unwrap();

    assert_eq!(
        flushed.regions,
        vec![
            RectRegion::new(0, 0, 8, 8),
            RectRegion::new(300, 200, 12, 12),
        ]
    );
    assert_eq!(flushed.coalesced_updates, 2);
}

#[test]
fn frame_pacer_merges_nearby_dirty_regions() {
    let start = tokio::time::Instant::now();
    let mut pacer = FramePacer::new(Duration::from_millis(16));

    assert!(pacer.queue(RectRegion::new(0, 0, 8, 8), start).is_some());
    assert!(pacer
        .queue(
            RectRegion::new(10, 10, 10, 10),
            start + Duration::from_millis(4),
        )
        .is_none());
    assert!(pacer
        .queue(
            RectRegion::new(16, 16, 10, 10),
            start + Duration::from_millis(8),
        )
        .is_none());

    let flushed = pacer.flush_due(start + Duration::from_millis(16)).unwrap();

    assert_eq!(flushed.regions, vec![RectRegion::new(10, 10, 16, 16)]);
    assert_eq!(flushed.coalesced_updates, 2);
}

#[test]
fn owned_region_frame_reuses_reserved_header_capacity() {
    let mut rgba = Vec::with_capacity(FRAME_HEADER_LEN + 8);
    rgba.extend_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255]);
    let ptr_before = rgba.as_ptr();
    let frame = RdpBitmapFrame {
        session_id: "rdp-test".to_string(),
        surface_id: 1,
        width: 1280,
        height: 720,
        x: 10,
        y: 20,
        region_width: 2,
        region_height: 1,
        header_prefixed: false,
        rgba,
    };
    let msg = build_region_frame_message_owned(frame).unwrap();
    assert_eq!(msg.as_ptr(), ptr_before, "应复用预留容量，不触发二次堆分配");
    assert_eq!(&msg[FRAME_HEADER_LEN..], &[1, 2, 3, 255, 4, 5, 6, 255]);
}

#[test]
fn prefixed_region_frame_returns_zero_copy_buffer_identical_to_unprefixed() {
    let pixels = [10, 20, 30, 255, 40, 50, 60, 255];
    let unprefixed = RdpBitmapFrame {
        session_id: "rdp-test".to_string(),
        surface_id: 1,
        width: 800,
        height: 600,
        x: 12,
        y: 34,
        region_width: 2,
        region_height: 1,
        header_prefixed: false,
        rgba: pixels.to_vec(),
    };
    let expected = build_region_frame_message(&unprefixed).unwrap();

    let mut prefixed_buf = Vec::with_capacity(FRAME_HEADER_LEN + pixels.len());
    prefixed_buf.resize(FRAME_HEADER_LEN, 0);
    prefixed_buf.extend_from_slice(&pixels);
    let ptr_before = prefixed_buf.as_ptr();
    let prefixed = RdpBitmapFrame {
        header_prefixed: true,
        rgba: prefixed_buf,
        ..unprefixed
    };
    assert_eq!(build_region_frame_message(&prefixed).unwrap(), expected);
    let actual = build_region_frame_message_owned(prefixed).unwrap();
    assert_eq!(
        actual.as_ptr(),
        ptr_before,
        "header_prefixed=true 应零拷贝直返原缓冲"
    );
    assert_eq!(actual, expected);
}

#[test]
fn frame_pacer_reset_clears_pending_regions() {
    let start = tokio::time::Instant::now();
    let mut pacer = FramePacer::new(Duration::from_millis(16));
    assert!(pacer.queue(RectRegion::new(0, 0, 8, 8), start).is_some());
    assert!(pacer
        .queue(
            RectRegion::new(10, 10, 8, 8),
            start + Duration::from_millis(2)
        )
        .is_none());
    assert!(pacer.next_deadline().is_some());
    pacer.reset();
    assert_eq!(pacer.next_deadline(), None);
    assert!(pacer
        .flush_pending(start + Duration::from_millis(20))
        .is_none());
}
