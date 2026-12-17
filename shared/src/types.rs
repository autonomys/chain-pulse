use sp_runtime::codec::Encode;
use subxt_core::constants::address::Address;

pub struct EventSegmentSize;

impl Address for EventSegmentSize {
    type Target = u32;

    fn pallet_name(&self) -> &str {
        "System"
    }

    fn constant_name(&self) -> &str {
        "EventSegmentSize"
    }
}

pub(crate) fn system_events_key() -> Vec<u8> {
    let a = sp_crypto_hashing::twox_128(b"System");
    let b = sp_crypto_hashing::twox_128(b"Events");
    let mut key = vec![];
    key.extend_from_slice(&a);
    key.extend_from_slice(&b);
    key
}

pub(crate) fn system_event_segment_key(segment: u32) -> Vec<u8> {
    let a = sp_crypto_hashing::twox_128(b"System");
    let b = sp_crypto_hashing::twox_128(b"EventSegments");
    let c = segment.encode();
    let mut key = vec![];
    key.extend_from_slice(&a);
    key.extend_from_slice(&b);
    key.extend_from_slice(&c);
    key
}

/// Number of segments the current block wrote. The runtime never clears `EventSegments`, so
/// any segment past these is left over from an earlier block and may not decode.
pub(crate) fn event_segment_count(event_count: u32, segment_size: u32) -> u32 {
    event_count.div_ceil(segment_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_segment_count_excludes_leftover_segments() {
        for (event_count, expected) in [(0, 0), (1, 1), (99, 1), (100, 1), (101, 2), (200, 2)] {
            assert_eq!(
                event_segment_count(event_count, 100),
                expected,
                "{event_count} events"
            );
        }
    }
}
