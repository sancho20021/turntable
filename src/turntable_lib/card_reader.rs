//! Draining the QR gun into the record tray.
//!
//! The gun may re-read the same card due to a shift in lighting / angle / etc.
//! A re-read is skipped while the tray still holds what that card resolved to,
//! which is what keeps a card lying in front of the lens from reloading itself.
//! Once the tray holds something else, the card is looked up again.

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

use crossbeam::channel::{Receiver, RecvTimeoutError, Sender};
use localdeck_qr_scanner::{
    PortOpenError, QrScanner, ScanEvent, ScannerStopped, extract_cardid, start_qr_scanner,
};

use crate::input_event::{AppEvent, InputEvent};
use crate::notices::Notices;
use crate::record::TrackRef;
use crate::tray::TrayState;

/// How long the staging thread blocks before checking whether the app is stopping.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The last card that reached the tray, and the track it resolved to. The path
/// is what the tray can be asked about; the library is never asked twice for it.
#[derive(Debug)]
pub(crate) struct Scanned {
    /// exactly what the gun read, unparsed
    payload: String,
    path: String,
}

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

/// Owns the gun and the thread draining it.
pub struct CardReader {
    scanner: QrScanner,
    staging: JoinHandle<()>,
}

/// Opens the gun and starts draining it.
///
/// The port is opened before the thread starts, so a caller that cannot run
/// without a scanner can refuse to start rather than discovering it later.
pub fn start(
    shutdown: Arc<AtomicBool>,
    resolver: Box<dyn CardResolver>,
    tracks: Sender<InputEvent>,
    tray: Arc<RwLock<TrayState>>,
    notices: Notices,
) -> Result<CardReader, PortOpenError> {
    let (events, scanner) = start_qr_scanner()?;

    let staging =
        std::thread::spawn(move || stage_scans(events, shutdown, resolver, tracks, tray, notices));

    Ok(CardReader { scanner, staging })
}

impl CardReader {
    /// Closes the port and joins both threads. Takes up to a second, which is
    /// how long the gun's read timeout can hold its thread.
    pub fn stop(self) {
        self.scanner.shutdown();
        if self.staging.join().is_err() {
            log::error!("Card reader staging thread panicked");
        }
    }
}

/// Sends each card the gun reads to the tray, skipping the re-reads of the one
/// already there.
fn stage_scans(
    events: Receiver<ScanEvent>,
    shutdown: Arc<AtomicBool>,
    mut resolver: Box<dyn CardResolver>,
    tracks: Sender<InputEvent>,
    tray: Arc<RwLock<TrayState>>,
    notices: Notices,
) {
    let mut last = None;

    while !shutdown.load(Ordering::Relaxed) {
        match events.recv_timeout(POLL_INTERVAL) {
            Ok(event) => {
                if stage_scan(
                    event,
                    &mut last,
                    resolver.as_mut(),
                    &tracks,
                    &tray,
                    &notices,
                )
                .is_break()
                {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            // On the way out the gun's thread is stopped first, so a disconnect
            // there is the expected end rather than something to report.
            Err(RecvTimeoutError::Disconnected) => {
                if !shutdown.load(Ordering::Relaxed) {
                    let fault = ScannerFault::Faulted("scanner thread stopped".to_string());
                    raise(&notices, fault);
                }
                break;
            }
        }
    }

    log::debug!("Card reader staging stopped");
}

/// Applies one message from the gun and says whether to keep reading. A fault
/// ends the loop, because the gun's own thread exits after reporting one.
pub(crate) fn stage_scan(
    event: ScanEvent,
    last: &mut Option<Scanned>,
    resolver: &mut dyn CardResolver,
    tracks: &Sender<InputEvent>,
    tray: &RwLock<TrayState>,
    notices: &Notices,
) -> ControlFlow<()> {
    let payload = match event {
        ScanEvent::Scan(payload) => payload,
        ScanEvent::Unreadable(why) => {
            log::warn!("unreadable scan: {why}");
            notices.warn("Could not read that card, scan it again");
            return ControlFlow::Continue(());
        }
        ScanEvent::Stopped(error) => {
            raise(notices, fault_of(error));
            return ControlFlow::Break(());
        }
    };

    if still_in_the_tray(last, &payload, tray) {
        return ControlFlow::Continue(());
    }

    log::info!("qr scan: {payload}");

    match resolver.resolve(&extract_cardid(&payload)) {
        Ok(track) => {
            let path = track.path.clone();
            if send_to_tray(tracks, notices, track) {
                *last = Some(Scanned { payload, path });
            }
        }
        Err(ResolveError::Unknown) => {
            log::warn!("card not in the library: {payload}");
            notices.warn(format!(
                "Card {} is not in the library",
                short_card(&payload)
            ));
        }
        Err(ResolveError::Failed(reason)) => {
            log::error!("cannot play card {payload}: {reason}");
            notices.error(format!("Card {}: {reason}", short_card(&payload)));
        }
    }

    ControlFlow::Continue(())
}

/// Whether this is the card whose track the tray already holds.
///
/// A card the library could not answer for never gets here, so repairing the
/// library and scanning the card again plays it.
fn still_in_the_tray(last: &Option<Scanned>, payload: &str, tray: &RwLock<TrayState>) -> bool {
    let Some(last) = last else {
        return false;
    };

    if last.payload != payload {
        return false;
    }

    match tray.read() {
        Ok(tray) => tray.holds(&last.path),
        Err(_) => {
            log::error!("cannot read the tray state, lock poisoned");
            false
        }
    }
}

/// Whether the track is on its way to the tray.
fn send_to_tray(tracks: &Sender<InputEvent>, notices: &Notices, track: TrackRef) -> bool {
    log::info!("card resolved to {}", track.path);

    match tracks.try_send(InputEvent::App(AppEvent::PrepareRecord(track))) {
        Ok(()) => true,
        Err(e) => {
            log::error!("cannot reach the record tray: {e}");
            notices.error(format!("Cannot reach the record tray: {e}"));
            false
        }
    }
}

/// The gun does not come back within a run - the staging loop ends on a fault -
/// so the notice stands for the rest of the session.
fn raise(notices: &Notices, fault: ScannerFault) {
    log::error!("qr scanner unusable: {fault}");

    notices.standing(match &fault {
        ScannerFault::Disconnected(reason) => format!("QR scanner disconnected: {reason}"),
        ScannerFault::Faulted(reason) => format!("QR scanner stopped working: {reason}"),
    });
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

/// Enough of a card id to tell two apart, which is all anyone does with one.
/// They are 64 hex characters, and the reason beside them is the part worth
/// reading.
fn short_card(payload: &str) -> String {
    const SHOWN: usize = 12;

    if payload.chars().count() <= SHOWN {
        return payload.to_string();
    }

    let head: String = payload.chars().take(SHOWN).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam::channel::bounded;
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

    /// A tray holding this track, which is all the reader asks it.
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

    /// One run of the staging logic: no port, no threads, no database. The tray
    /// takes whatever it is sent, the way the real one does.
    fn run(events: Vec<ScanEvent>, mut library: Library) -> Run {
        let (tracks, sent) = bounded(16);
        let tray = RwLock::new(TrayState::Empty);
        let notices = Notices::new();
        let mut last = None;
        let mut prepared = 0;

        for event in events {
            let flow = stage_scan(event, &mut last, &mut library, &tracks, &tray, &notices);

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
            lookups: library.lookups,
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
        let mut library = Library::holding_everything();
        let (tracks, sent) = bounded(16);
        let tray = RwLock::new(TrayState::Empty);
        let notices = Notices::new();
        let mut last = None;

        let mut present = |library: &mut Library, tray: &RwLock<TrayState>| {
            let _ = stage_scan(scan("1701"), &mut last, library, &tracks, tray, &notices);
        };

        present(&mut library, &tray);
        *tray.write().expect("tray lock") = holding("/music/track.flac");

        present(&mut library, &tray);
        assert_eq!(
            library.lookups, 1,
            "the card in the tray was looked up again"
        );

        *tray.write().expect("tray lock") = holding("/music/dropped.flac");

        present(&mut library, &tray);
        assert_eq!(library.lookups, 2, "the card never came back");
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
            short_card("003778873f9d0ca7c5c1a9519dafdd6eadec051f26aa0f7ab83e17eeba3032a4");

        assert_eq!(shortened, "003778873f9d…");
        assert!(shortened.chars().count() < 20, "{shortened} is still long");
    }

    /// Newer cards carry a bare track id, which is short enough to read whole.
    #[test]
    fn a_short_card_id_is_left_alone() {
        assert_eq!(short_card("1701"), "1701");
    }

    /// Anything with a QR code on it can reach the gun, and a stray payload must
    /// not be cut mid-character.
    #[test]
    fn a_multibyte_payload_is_cut_on_a_character() {
        assert_eq!(short_card("ααααααααααααααα"), "αααααααααααα…");
    }
}
