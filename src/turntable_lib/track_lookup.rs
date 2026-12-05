//! Turning card ids and track ids into records on the tray.
//!
//! Ids arrive from the QR gun and from requests typed by the user, and both go
//! through one [`TrackLookup`] on one thread, the only one that touches the
//! library.
//!
//! The gun may re-read the same card due to a shift in lighting / angle / etc.
//! An id is skipped while the tray still holds what it resolved to, which is
//! what keeps a card lying in front of the lens from reloading itself. Once the
//! tray holds something else, the id is looked up again.

use std::{
    fmt,
    io::ErrorKind,
    ops::ControlFlow,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use crossbeam::channel::{Receiver, Sender, bounded, never, select};
use localdeck_qr_scanner::{QrScanner, ScanEvent, ScannerStopped, extract_cardid};

use crate::input_event::{AppEvent, InputEvent};
use crate::notices::Notices;
use crate::record::TrackRef;
use crate::tray::TrayState;

/// How long the lookup thread blocks before checking whether the app is stopping.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Typed requests waiting for the lookup. A person types them, so a few is
/// plenty.
const REQUEST_QUEUE_LEN: usize = 4;

/// A card's track, if the library has one.
pub trait CardResolver: Send {
    fn resolve(&mut self, card_id: &str) -> Result<TrackRef, ResolveError>;
}

#[derive(Debug, Clone)]
pub enum ResolveError {
    /// No such card in the library.
    Unknown,
    /// The card is known but its track could not be produced.
    Failed(String),
}

/// Why the gun cannot be trusted right now.
#[derive(Debug, Clone)]
pub enum ScannerFault {
    Disconnected(String),
    Faulted(String),
}

impl fmt::Display for ScannerFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScannerFault::Disconnected(message) => write!(f, "DISCONNECTED: {message}"),
            ScannerFault::Faulted(message) => write!(f, "FAULTED: {message}"),
        }
    }
}

/// The last id that reached the tray, and the track it resolved to. The path is
/// what the tray can be asked about without asking the library again.
#[derive(Debug)]
struct Resolved {
    id: String,
    path: String,
}

/// Looks up ids in the library and sends what they resolve to the tray.
pub(crate) struct TrackLookup<R> {
    resolver: R,
    last: Option<Resolved>,
    tracks: Sender<InputEvent>,
    tray: Arc<RwLock<TrayState>>,
    notices: Notices,
}

impl<R: CardResolver> TrackLookup<R> {
    pub(crate) fn new(
        resolver: R,
        tracks: Sender<InputEvent>,
        tray: Arc<RwLock<TrayState>>,
        notices: Notices,
    ) -> Self {
        Self {
            resolver,
            last: None,
            tracks,
            tray,
            notices,
        }
    }

    /// Sends the track behind a card id or track id to the tray, unless the tray
    /// already holds it.
    pub(crate) fn find(&mut self, id: String) {
        if self.still_in_the_tray(&id) {
            return;
        }

        log::info!("looking up {id}");

        match self.resolver.resolve(&id) {
            Ok(track) => {
                let path = track.path.clone();
                if self.send_to_tray(track) {
                    self.last = Some(Resolved { id, path });
                }
            }
            Err(ResolveError::Unknown) => {
                log::warn!("not in the library: {id}");
                self.notices
                    .warn(format!("{} is not in the library", short_id(&id)));
            }
            Err(ResolveError::Failed(reason)) => {
                log::error!("cannot play {id}: {reason}");
                self.notices.error(format!("{}: {reason}", short_id(&id)));
            }
        }
    }

    /// Applies one message from the gun and says whether it is still reading.
    pub(crate) fn scanned(&mut self, event: ScanEvent) -> ControlFlow<()> {
        match event {
            ScanEvent::Scan(payload) => self.find(extract_cardid(&payload)),
            ScanEvent::Unreadable(why) => {
                log::warn!("unreadable scan: {why}");
                self.notices.warn("Could not read that card, scan it again");
            }
            ScanEvent::Stopped(error) => {
                self.raise(fault_of(error));
                return ControlFlow::Break(());
            }
        }

        ControlFlow::Continue(())
    }

    /// Whether this is the id whose track the tray already holds.
    ///
    /// An id the library could not answer for never gets here, so repairing the
    /// library and asking again plays it.
    fn still_in_the_tray(&self, id: &str) -> bool {
        let Some(last) = &self.last else {
            return false;
        };

        if last.id != id {
            return false;
        }

        match self.tray.read() {
            Ok(tray) => tray.holds(&last.path),
            Err(_) => {
                log::error!("cannot read the tray state, lock poisoned");
                false
            }
        }
    }

    /// Whether the track is on its way to the tray.
    fn send_to_tray(&self, track: TrackRef) -> bool {
        log::info!("resolved to {}", track.path);

        match self
            .tracks
            .try_send(InputEvent::App(AppEvent::PrepareRecord(track)))
        {
            Ok(()) => true,
            Err(e) => {
                log::error!("cannot reach the record tray: {e}");
                self.notices
                    .error(format!("Cannot reach the record tray: {e}"));
                false
            }
        }
    }

    /// The gun does not come back within a run, so the notice stands for the
    /// rest of the session.
    fn raise(&self, fault: ScannerFault) {
        log::error!("qr scanner unusable: {fault}");

        self.notices.standing(match &fault {
            ScannerFault::Disconnected(reason) => format!("QR scanner disconnected: {reason}"),
            ScannerFault::Faulted(reason) => format!("QR scanner stopped working: {reason}"),
        });
    }
}

/// The card half of a run: the lookup thread, and the gun feeding it if there is
/// one.
pub struct Cards {
    scanner: Option<QrScanner>,
    thread: JoinHandle<()>,
    /// where typed ids go
    pub requests: Sender<String>,
}

/// Starts the lookup thread. `gun` is what
/// [`localdeck_qr_scanner::start_qr_scanner`] returned, for a run that has one.
pub fn start<R: CardResolver + 'static>(
    resolver: R,
    gun: Option<(Receiver<ScanEvent>, QrScanner)>,
    tracks: Sender<InputEvent>,
    tray: Arc<RwLock<TrayState>>,
    notices: Notices,
    shutdown: Arc<AtomicBool>,
) -> Cards {
    let (requests, requested) = bounded(REQUEST_QUEUE_LEN);
    let (scans, scanner) = match gun {
        Some((scans, scanner)) => (scans, Some(scanner)),
        None => (never(), None),
    };

    let lookup = TrackLookup::new(resolver, tracks, tray, notices);
    let thread = std::thread::spawn(move || serve(lookup, scans, requested, shutdown));

    Cards {
        scanner,
        thread,
        requests,
    }
}

impl Cards {
    /// Closes the port and joins the threads. Takes up to a second with a gun,
    /// which is how long its read timeout can hold its thread.
    pub fn stop(self) {
        if let Some(scanner) = self.scanner {
            scanner.shutdown();
        }
        if self.thread.join().is_err() {
            log::error!("Track lookup thread panicked");
        }
    }
}

/// Answers the gun and typed requests until the app stops. A gun that stops is
/// dropped, and typed requests go on being answered.
fn serve<R: CardResolver>(
    mut lookup: TrackLookup<R>,
    mut scans: Receiver<ScanEvent>,
    requested: Receiver<String>,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::Relaxed) {
        select! {
            recv(scans) -> event => {
                let reading = match event {
                    Ok(event) => lookup.scanned(event).is_continue(),
                    // On the way out the gun's thread is stopped first, so a
                    // disconnect there is the expected end.
                    Err(_) => {
                        if !shutdown.load(Ordering::Relaxed) {
                            lookup.raise(ScannerFault::Faulted(
                                "scanner thread stopped".to_string(),
                            ));
                        }
                        false
                    }
                };

                if !reading {
                    scans = never();
                }
            }
            recv(requested) -> id => match id {
                Ok(id) => lookup.find(id),
                Err(_) => break,
            },
            default(POLL_INTERVAL) => (),
        }
    }

    log::debug!("Track lookup stopped");
}

/// Separates a gun that has left the bus from one that is still there and
/// misbehaving, which are different things to tell the user.
fn fault_of(stopped: ScannerStopped) -> ScannerFault {
    let ScannerStopped { kind, message } = stopped;

    match kind {
        ErrorKind::NotFound
        | ErrorKind::NotConnected
        | ErrorKind::BrokenPipe
        | ErrorKind::ConnectionAborted
        | ErrorKind::UnexpectedEof => ScannerFault::Disconnected(message),
        _ => ScannerFault::Faulted(message),
    }
}

/// Enough of an id to tell two apart, which is all anyone does with one. Card
/// ids are 64 hex characters, and the reason beside them is the part worth
/// reading.
fn short_id(id: &str) -> String {
    const SHOWN: usize = 12;

    if id.chars().count() <= SHOWN {
        return id.to_string();
    }

    let head: String = id.chars().take(SHOWN).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam::channel::unbounded;
    use std::time::Instant;

    /// Answers every card with the same track, and counts how often it was asked.
    struct Library {
        answer: Result<TrackRef, ResolveError>,
        /// Answers the second lookup onwards.
        then: Option<Result<TrackRef, ResolveError>>,
        lookups: usize,
    }

    impl Library {
        fn holding_everything() -> Self {
            Self {
                answer: Ok(track()),
                then: None,
                lookups: 0,
            }
        }

        fn holding_nothing() -> Self {
            Self {
                answer: Err(ResolveError::Unknown),
                then: None,
                lookups: 0,
            }
        }

        /// A card the library knows, whose track has no file until someone adds
        /// one between two scans.
        fn missing_a_file_until_repaired() -> Self {
            Self {
                answer: Err(ResolveError::Failed(
                    "no file recorded for this track".to_string(),
                )),
                then: Some(Ok(track())),
                lookups: 0,
            }
        }
    }

    impl CardResolver for Library {
        fn resolve(&mut self, _card_id: &str) -> Result<TrackRef, ResolveError> {
            self.lookups += 1;

            match &self.then {
                Some(answer) if self.lookups > 1 => answer.clone(),
                _ => self.answer.clone(),
            }
        }
    }

    fn track() -> TrackRef {
        TrackRef {
            path: "/music/track.flac".to_string(),
            meta: None,
        }
    }

    /// A tray holding this track, which is all the lookup asks it.
    fn holding(path: &str) -> TrayState {
        TrayState::Preparing {
            track: TrackRef {
                path: path.to_string(),
                meta: None,
            },
            since: Instant::now(),
            queued: None,
        }
    }

    /// One run of the gun's messages through the lookup: no port, no threads, no
    /// database. The tray takes whatever it is sent, the way the real one does.
    fn run(events: Vec<ScanEvent>, library: Library) -> Run {
        let (tracks, sent) = bounded(16);
        let tray = Arc::new(RwLock::new(TrayState::Empty));
        let mut lookup = TrackLookup::new(library, tracks, Arc::clone(&tray), Notices::new());
        let mut prepared = 0;

        for event in events {
            let flow = lookup.scanned(event);

            for event in sent.try_iter() {
                if let InputEvent::App(AppEvent::PrepareRecord(track)) = event {
                    prepared += 1;
                    *tray.write().expect("tray lock") = holding(&track.path);
                }
            }

            if flow.is_break() {
                break;
            }
        }

        Run {
            prepared,
            lookups: lookup.resolver.lookups,
        }
    }

    struct Run {
        /// `PrepareRecord` events that reached the tray.
        prepared: usize,
        lookups: usize,
    }

    fn scan(payload: &str) -> ScanEvent {
        ScanEvent::Scan(payload.to_string())
    }

    /// A card the gun saw and could not make out.
    fn unreadable() -> ScanEvent {
        ScanEvent::Unreadable("stream did not contain valid UTF-8".to_string())
    }

    fn scanner_stopped(kind: ErrorKind) -> ScannerStopped {
        ScannerStopped {
            kind,
            message: "device went away".to_string(),
        }
    }

    /// The whole point of the module: a card left in front of the gun is read
    /// over and over, and must be looked up and sent to the tray exactly once.
    #[test]
    fn a_card_read_fifty_times_is_prepared_once() {
        let scans = (0..50).map(|_| scan("1701")).collect();
        let run = run(scans, Library::holding_everything());

        assert_eq!(run.lookups, 1, "the library was asked more than once");
        assert_eq!(
            run.prepared, 1,
            "the track was sent to the tray more than once"
        );
    }

    /// The tray is what the skipping hangs on, so a card whose track has been
    /// replaced is a card to look up again.
    #[test]
    fn a_card_is_looked_up_again_once_its_track_leaves_the_tray() {
        let (tracks, sent) = bounded(16);
        let tray = Arc::new(RwLock::new(TrayState::Empty));
        let mut lookup = TrackLookup::new(
            Library::holding_everything(),
            tracks,
            Arc::clone(&tray),
            Notices::new(),
        );

        let _ = lookup.scanned(scan("1701"));
        *tray.write().expect("tray lock") = holding("/music/track.flac");

        let _ = lookup.scanned(scan("1701"));
        assert_eq!(
            lookup.resolver.lookups, 1,
            "the card in the tray was looked up again"
        );

        *tray.write().expect("tray lock") = holding("/music/dropped.flac");

        let _ = lookup.scanned(scan("1701"));
        assert_eq!(lookup.resolver.lookups, 2, "the card never came back");
        assert_eq!(sent.try_iter().count(), 2);
    }

    #[test]
    fn a_different_card_is_looked_up_and_sent() {
        let scans = vec![scan("1701"), scan("1701"), scan("42")];
        let run = run(scans, Library::holding_everything());

        assert_eq!(run.lookups, 2);
        assert_eq!(run.prepared, 2);
    }

    /// Anything with a QR code on it can end up in front of the gun, so a card
    /// the library does not have must leave the tray alone.
    #[test]
    fn an_unknown_card_reaches_the_tray_as_nothing() {
        let run = run(vec![scan("a wifi code")], Library::holding_nothing());

        assert_eq!(run.prepared, 0, "an unknown card was sent to the tray");
    }

    /// The card is put in front of the gun again once its file is in the
    /// library, and the gun re-reads it on a shift in lighting or angle.
    #[test]
    fn a_card_repaired_between_scans_reaches_the_tray() {
        let run = run(
            vec![scan("1701"), scan("1701")],
            Library::missing_a_file_until_repaired(),
        );

        assert_eq!(run.lookups, 2, "the library was never asked again");
        assert_eq!(run.prepared, 1, "the repaired track never reached the tray");
    }

    #[test]
    fn an_unknown_card_is_looked_up_again_on_the_next_scan() {
        let run = run(
            vec![scan("a wifi code"), scan("a wifi code")],
            Library::holding_nothing(),
        );

        assert_eq!(run.lookups, 2);
    }

    /// The gun's thread exits on a fault, so nothing it says afterwards is read.
    #[test]
    fn a_fault_ends_the_reading() {
        let run = run(
            vec![
                scan("1701"),
                ScanEvent::Stopped(scanner_stopped(ErrorKind::BrokenPipe)),
                scan("42"),
            ],
            Library::holding_everything(),
        );

        assert_eq!(run.prepared, 1, "a card was read after the gun stopped");
    }

    /// The gun is still reading, so the next card must go through as normal.
    #[test]
    fn a_card_after_an_unreadable_scan_is_still_played() {
        let run = run(
            vec![unreadable(), scan("42")],
            Library::holding_everything(),
        );

        assert_eq!(run.prepared, 1, "the card after a bad scan never played");
    }

    /// The lookup thread as `start` runs it, fed by hand.
    struct Serving {
        requests: Sender<String>,
        sent: Receiver<InputEvent>,
        notices: Notices,
        shutdown: Arc<AtomicBool>,
        thread: JoinHandle<()>,
    }

    fn serving(scans: Receiver<ScanEvent>) -> Serving {
        let (tracks, sent) = bounded(16);
        let (requests, requested) = bounded(REQUEST_QUEUE_LEN);
        let notices = Notices::new();
        let shutdown = Arc::new(AtomicBool::new(false));

        let lookup = TrackLookup::new(
            Library::holding_everything(),
            tracks,
            Arc::new(RwLock::new(TrayState::Empty)),
            notices.clone(),
        );
        let stop = Arc::clone(&shutdown);
        let thread = std::thread::spawn(move || serve(lookup, scans, requested, stop));

        Serving {
            requests,
            sent,
            notices,
            shutdown,
            thread,
        }
    }

    impl Serving {
        /// The path of the next track sent to the tray, if one comes.
        fn prepared(&self) -> Option<String> {
            match self.sent.recv_timeout(Duration::from_secs(1)) {
                Ok(InputEvent::App(AppEvent::PrepareRecord(track))) => Some(track.path),
                _ => None,
            }
        }

        fn stop(self) {
            self.shutdown.store(true, Ordering::Relaxed);
            self.thread.join().expect("lookup thread panicked");
        }
    }

    /// A run with the library and no gun, which is what typing an id is for.
    #[test]
    fn a_typed_id_reaches_the_tray_without_a_gun() {
        let serving = serving(never());

        serving
            .requests
            .send("57".to_string())
            .expect("lookup is listening");

        assert_eq!(serving.prepared().as_deref(), Some("/music/track.flac"));
        serving.stop();
    }

    /// Unplugging the gun costs scanning and nothing else.
    #[test]
    fn a_typed_id_still_reaches_the_tray_after_the_gun_dies() {
        let (gun, scans) = unbounded();
        let serving = serving(scans);

        gun.send(ScanEvent::Stopped(scanner_stopped(ErrorKind::BrokenPipe)))
            .expect("lookup is listening");

        let waited = Instant::now();
        while serving.notices.current().is_none() {
            assert!(
                waited.elapsed() < Duration::from_secs(1),
                "the dead gun was never reported"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        serving
            .requests
            .send("57".to_string())
            .expect("lookup is listening");

        assert_eq!(
            serving.prepared().as_deref(),
            Some("/music/track.flac"),
            "a dead gun took typed ids down with it"
        );
        serving.stop();
    }

    /// The TUI says which of the two happened, so they must not collapse.
    #[test]
    fn a_vanished_gun_reads_differently_from_a_misbehaving_one() {
        assert!(matches!(
            fault_of(scanner_stopped(ErrorKind::NotConnected)),
            ScannerFault::Disconnected(_)
        ));
        assert!(matches!(
            fault_of(scanner_stopped(ErrorKind::PermissionDenied)),
            ScannerFault::Faulted(_)
        ));
    }

    /// A real card id, which has to leave room for the reason beside it.
    #[test]
    fn a_long_card_id_is_cut_short() {
        let shortened =
            short_id("003778873f9d0ca7c5c1a9519dafdd6eadec051f26aa0f7ab83e17eeba3032a4");

        assert_eq!(shortened, "003778873f9d…");
        assert!(shortened.chars().count() < 20, "{shortened} is still long");
    }

    /// Newer cards carry a bare track id, which is short enough to read whole.
    #[test]
    fn a_short_card_id_is_left_alone() {
        assert_eq!(short_id("1701"), "1701");
    }

    /// Anything with a QR code on it can reach the gun, and a stray payload must
    /// not be cut mid-character.
    #[test]
    fn a_multibyte_payload_is_cut_on_a_character() {
        assert_eq!(short_id("ααααααααααααααα"), "αααααααααααα…");
    }
}
