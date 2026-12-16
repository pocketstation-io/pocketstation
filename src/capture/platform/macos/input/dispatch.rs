//! Preallocated native input handoff. The reader owns conversion and framing.

use super::{CaptureError, CaptureObservationCounters, InputCaptureTimestamp};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

// Keep the former eight queued packets and one deferred packet drainable
// by the reader, even if capture ends immediately. One more buffer allows
// that reader to own a packet while the producer fills the ring.
const QUEUE_CAPACITY: usize = 9;
const PACKETS: usize = QUEUE_CAPACITY + 1;

pub(super) struct InputDispatch {
    packets: Producer<NativeInputPacket>,
    available: Consumer<NativeInputPacket>,
    capacity_bytes: usize,
    counters: CaptureObservationCounters,
    discontinuity: Arc<AtomicBool>,
}

pub(super) struct InputReader {
    pub packets: Consumer<NativeInputPacket>,
    pub recycle: Producer<NativeInputPacket>,
}

impl InputDispatch {
    pub(super) fn new(
        capacity_bytes: usize,
        counters: CaptureObservationCounters,
        discontinuity: Arc<AtomicBool>,
    ) -> Result<(Self, InputReader), CaptureError> {
        let (packets, reader) = RingBuffer::new(QUEUE_CAPACITY);
        let (mut recycle, available) = RingBuffer::new(PACKETS);
        for _ in 0..PACKETS {
            recycle
                .push(NativeInputPacket::new(capacity_bytes))
                .map_err(|_| {
                    CaptureError::BackendInit("input packet pool initialization failed".to_owned())
                })?;
        }
        Ok((
            Self {
                packets,
                available,
                capacity_bytes,
                counters,
                discontinuity,
            },
            InputReader {
                packets: reader,
                recycle,
            },
        ))
    }

    pub(super) fn submit(
        &mut self,
        bytes: &[u8],
        valid_format: bool,
        timestamp: InputCaptureTimestamp,
    ) {
        self.counters.observe_callback_buffer();
        if !valid_format || bytes.len() > self.capacity_bytes {
            self.counters.observe_oversized_buffer();
            self.discontinuity.store(true, Ordering::Release);
            return;
        }
        // Reserve first. On overflow the newest input is genuinely lost.
        // No owned packet has to be dropped or retried in the callback.
        let Ok(slot) = self.packets.write_chunk_uninit(1) else {
            self.counters.observe_dispatch_queue_full();
            self.discontinuity.store(true, Ordering::Release);
            return;
        };
        let Ok(mut packet) = self.available.pop() else {
            self.counters.observe_pool_exhaustion();
            self.discontinuity.store(true, Ordering::Release);
            return;
        };
        packet.storage[..bytes.len()].copy_from_slice(bytes);
        packet.length_bytes = bytes.len();
        if timestamp.epoch_clamped {
            self.counters.observe_timestamp_epoch_clamp();
        }
        packet.timestamp_ns = timestamp.timestamp_ns;
        packet.starts_after_discontinuity = self.discontinuity.swap(false, Ordering::AcqRel);
        slot.fill_from_iter([packet]);
    }
}

pub(super) struct NativeInputPacket {
    storage: Box<[u8]>,
    length_bytes: usize,
    pub timestamp_ns: u64,
    pub starts_after_discontinuity: bool,
}

impl NativeInputPacket {
    fn new(capacity_bytes: usize) -> Self {
        Self {
            storage: vec![0; capacity_bytes].into_boxed_slice(),
            length_bytes: 0,
            timestamp_ns: 1,
            starts_after_discontinuity: false,
        }
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.storage[..self.length_bytes]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_no_alloc::{assert_no_alloc, AllocDisabler};

    #[global_allocator]
    static ALLOCATOR: AllocDisabler = AllocDisabler;

    fn pair() -> (InputDispatch, InputReader) {
        InputDispatch::new(
            1,
            CaptureObservationCounters::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap()
    }

    fn send(sender: &mut InputDispatch, n: u8) {
        assert_no_alloc(|| {
            sender.submit(
                &[n],
                true,
                InputCaptureTimestamp {
                    timestamp_ns: u64::from(n) + 1,
                    epoch_clamped: false,
                },
            )
        });
    }

    fn read(reader: &mut InputReader, n: u8, interrupted: bool) {
        let packet = reader
            .packets
            .pop()
            .expect("accepted input must be drainable");
        assert_eq!(packet.bytes(), &[n]);
        assert_eq!(packet.timestamp_ns, u64::from(n) + 1);
        assert_eq!(packet.starts_after_discontinuity, interrupted);
        assert!(reader.recycle.push(packet).is_ok());
    }

    #[test]
    fn given_input_dispatch_burst_when_reader_catches_up_then_no_false_reset() {
        let (mut sender, mut reader) = pair();
        for n in 0..9 {
            send(&mut sender, n);
        }
        for n in 0..8 {
            read(&mut reader, n, false);
        }
        send(&mut sender, 9);
        read(&mut reader, 8, false);
        read(&mut reader, 9, false);
        assert_eq!(sender.counters.snapshot().dispatch_queue_full_total, 0);
    }

    #[test]
    fn given_input_dispatch_burst_when_callbacks_end_then_queued_tail_drains() {
        let (mut sender, mut reader) = pair();
        for n in 0..9 {
            send(&mut sender, n);
        }
        drop(sender);
        for n in 0..9 {
            let packet = reader
                .packets
                .pop()
                .expect("last packet cannot require another callback");
            assert_eq!(packet.bytes(), &[n]);
            assert!(!packet.starts_after_discontinuity);
        }
        assert!(reader.packets.pop().is_err());
    }

    #[test]
    fn given_input_dispatch_full_when_newest_is_lost_then_only_next_survivor_resets() {
        let (mut sender, mut reader) = pair();
        for n in 0..11 {
            send(&mut sender, n);
        }
        for n in 0..8 {
            read(&mut reader, n, false);
        }
        send(&mut sender, 11);
        send(&mut sender, 12);
        read(&mut reader, 8, false);
        read(&mut reader, 11, true);
        read(&mut reader, 12, false);
        let counters = sender.counters.snapshot();
        assert_eq!(counters.dispatch_queue_full_total, 2);
        assert_eq!(counters.pool_exhausted_total, 0);
        assert_eq!(counters.callback_buffers_total, 13);
    }

    #[test]
    fn given_input_dispatch_faults_when_resuming_then_each_break_is_reported() {
        let (mut sender, mut reader) = pair();
        sender.discontinuity.store(true, Ordering::Release);
        send(&mut sender, 1);
        read(&mut reader, 1, true);
        let timestamp = InputCaptureTimestamp {
            timestamp_ns: 3,
            epoch_clamped: false,
        };
        assert_no_alloc(|| sender.submit(&[2, 2], true, timestamp));
        send(&mut sender, 3);
        read(&mut reader, 3, true);
        send(&mut sender, 4);
        read(&mut reader, 4, false);
        assert_eq!(sender.counters.snapshot().oversized_buffer_total, 1);
        assert_eq!(sender.counters.snapshot().dispatch_queue_full_total, 0);
    }

    #[test]
    fn given_input_dispatch_wraparound_when_recycling_then_storage_is_reused_without_loss() {
        let (mut sender, mut reader) = pair();
        for _ in 0..1024 {
            for n in 0..9 {
                send(&mut sender, n);
            }
            for n in 0..9 {
                read(&mut reader, n, false);
            }
        }
        assert_eq!(sender.counters.snapshot().callback_buffers_total, 9216);
        assert_eq!(sender.counters.snapshot().dispatch_queue_full_total, 0);
    }
}
