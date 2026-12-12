use std::{marker::PhantomData, sync::Arc, time::Instant};

use crossbeam::atomic::AtomicCell;

use crate::record::{INanos, UNanos};

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct PlatterSample {
    /// When the sample was recorded
    pub timestamp_nanos: UNanos,
    /// Record position in nanoseconds from the start
    pub record_pos: INanos,
    /// Speed the record moves at, 1.0 being nominal. Zero while the platter
    /// is held: the hand sets the position and its speed is not known here.
    pub speed: f64,
    /// Changes when the position breaks from the sample before it: a jump,
    /// play or stop. The audio thread smooths motion within one epoch only.
    pub epoch: u32,
}

#[derive(Debug)]
pub struct Write;
#[derive(Debug)]
pub struct Read;

#[derive(Debug)]
pub struct VirtualPlatter<Mode> {
    playhead: Arc<AtomicCell<PlatterSample>>,
    base_time: Instant,
    _mode: PhantomData<Mode>,
}

pub type ReadablePlatter = VirtualPlatter<Read>;
pub type WritablePlatter = VirtualPlatter<Write>;

impl Clone for ReadablePlatter {
    fn clone(&self) -> Self {
        Self {
            playhead: self.playhead.clone(),
            base_time: self.base_time.clone(),
            _mode: self._mode.clone(),
        }
    }
}

pub fn new_platter() -> (VirtualPlatter<Write>, VirtualPlatter<Read>) {
    let base_time = Instant::now();
    let playhead = Arc::new(AtomicCell::new(PlatterSample {
        timestamp_nanos: UNanos(0),
        record_pos: INanos(0),
        speed: 0.,
        epoch: 0,
    }));
    let write = VirtualPlatter {
        playhead: Arc::clone(&playhead),
        base_time,
        _mode: PhantomData,
    };
    let read = VirtualPlatter {
        playhead,
        base_time,
        _mode: PhantomData,
    };
    (write, read)
}

impl<AnyMode> VirtualPlatter<AnyMode> {
    /// timestamp of Instant::now relative to base_time in nanos
    pub fn now(&self) -> UNanos {
        UNanos((Instant::now() - self.base_time).as_nanos() as u64)
    }

    /// Retrieves current playhead position
    pub fn get_playhead(&self) -> PlatterSample {
        self.playhead.load()
    }

    pub fn timestamp(&self, timestamp: Instant) -> UNanos {
        UNanos((timestamp - self.base_time).as_nanos() as u64)
    }
}

impl VirtualPlatter<Write> {
    /// Moves the playhead on from the last sample.
    pub fn update_playhead(&mut self, record_pos: INanos, timestamp_nanos: UNanos, speed: f64) {
        let epoch = self.playhead.load().epoch;
        self.playhead.store(PlatterSample {
            timestamp_nanos,
            record_pos,
            speed,
            epoch,
        });
    }

    /// Puts the playhead down in a new epoch, so the audio thread starts
    /// rendering from here at `speed`, with nothing carried over from before.
    pub fn reseat_playhead(&mut self, record_pos: INanos, timestamp_nanos: UNanos, speed: f64) {
        let epoch = self.playhead.load().epoch.wrapping_add(1);
        self.playhead.store(PlatterSample {
            timestamp_nanos,
            record_pos,
            speed,
            epoch,
        });
    }
}
