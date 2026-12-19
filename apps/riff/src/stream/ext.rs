//! Riff: the player buffers that songs from the other sources need. Kept apart from
//! `stream.rs`, which follows upstream; this is a child of it, to build a `Shared` the way
//! its own constructors do.

use std::sync::Arc;

use bytes::Bytes;

use super::{Shared, block_count, block_start};

impl Shared {
    /// The buffer of a station (`sources::live`): nothing to download and no end to come
    /// to. Its decoder isn't made from the buffer, so it holds no blocks.
    pub fn live() -> Arc<Self> {
        let shared = Self::build(0, 0, false, 0, None, false, true, None, false);
        shared.done.send_replace(true);
        shared
    }

    /// A buffer that already holds a whole file of any format, to be probed for what it is
    /// (`feed`): a file from disk, or one fetched whole from a server that doesn't serve ranges.
    pub fn whole(data: Vec<u8>, duration_ms: u64) -> Arc<Self> {
        let total = data.len() as u64;
        let data = Bytes::from(data);
        let shared = Self::build(block_count(total), total, false, duration_ms, None, false, true, None, false);
        let n = shared.inner.lock().unwrap().blocks.len();
        let blocks: Vec<Option<Bytes>> = (0..n).map(|i| Some(data.slice(block_start(i) as usize..block_start(i + 1).min(total) as usize))).collect();
        {
            let mut inner = shared.inner.lock().unwrap();
            inner.blocks = blocks;
            inner.ever = vec![true; n];
            inner.fetched = n;
        }
        shared.done.send_replace(true);
        shared
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_station_has_no_blocks_and_is_finished_for_whoever_waits_on_it() {
        let live = Shared::live();
        assert!(live.feed && live.is_complete() && live.error().is_none());
        assert_eq!((live.total, live.duration_ms), (0, 0));
    }

    #[test]
    fn a_whole_file_is_complete_and_reads_back_as_it_was() {
        let data: Vec<u8> = (0..700_000u32).map(|i| (i % 253) as u8).collect();
        let shared = Shared::whole(data.clone(), 4000);
        assert!(shared.is_complete() && shared.feed && !shared.opus);
        assert_eq!((shared.total, shared.duration_ms), (700_000, 4000));
        assert_eq!(shared.bytes().unwrap(), data);
    }
}
