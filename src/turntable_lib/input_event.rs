use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use crate::{deck_controller::DeckId, record::TrackRef};

/// Anything an input source can produce.
///
/// Input sources (the SDL window today; a MIDI controller and the TUI later)
/// speak only this vocabulary, so the app loop is the single place that knows
/// how a gesture becomes an action.
#[derive(Debug)]
pub enum InputEvent {
    /// Addressed at one deck. How the deck is chosen is the source's business:
    /// the SDL source tags everything with its currently active deck, whereas a
    /// MIDI controller names the deck in the message itself.
    Deck(DeckId, DeckEvent),
    /// Addressed at the app as a whole.
    App(AppEvent),
}

/// How an input source picks the deck a control acts on.
#[derive(Debug, Clone)]
pub enum DeckAddressing {
    /// One set of controls, pointed at one deck at a time. The source writes
    /// the deck's index here.
    Selected(Arc<AtomicUsize>),
    /// Every deck has its own controls.
    PerDeck,
}

impl DeckAddressing {
    /// The deck the controls point at, under [`Self::Selected`].
    pub fn selected(&self) -> Option<usize> {
        match self {
            Self::Selected(deck) => Some(deck.load(Ordering::Relaxed)),
            Self::PerDeck => None,
        }
    }

    /// How to load the record in the tray with this source.
    pub fn load_hint(&self) -> String {
        match self {
            Self::Selected(deck) => {
                format!("Enter → load on Deck {}", deck.load(Ordering::Relaxed) + 1)
            }
            Self::PerDeck => "press LOAD on a deck".to_string(),
        }
    }
}

/// A command that belongs to no particular deck.
#[derive(Debug)]
pub enum AppEvent {
    /// A track was handed to the app (drag & drop, or a scanned card). It goes
    /// in the record tray, and a later `LoadRecord` picks the deck.
    PrepareRecord(TrackRef),
    /// A card id or track id the user asked for. The library turns it into a
    /// `PrepareRecord`.
    TrackRequested(String),
    /// Start recording the set, or stop the recording in progress.
    ToggleRecording,
    /// Shut the app down.
    Quit,
}

/// A deck command, with the moment the input device produced it. Scratch timing
/// is derived from these timestamps, so they are taken at the source rather than
/// wherever the command is finally applied.
#[derive(Debug)]
pub struct DeckEvent {
    pub command: DeckCommand,
    pub timestamp: Instant,
}

/// What one deck was told to do, independent of the device that said so.
///
/// The scratch variants carry an absolute **input position** in *input units*,
/// whose physical meaning is defined by the source device and its
/// [`crate::input_profile::InputProfile`] (touchpad pixels, jog wheel ticks).
/// The position only has to be absolute and monotonic in the direction of
/// travel; its origin is irrelevant, since scratching is anchored on the
/// position seen at [`DeckCommand::ScratchStart`].
#[derive(Debug)]
pub enum DeckCommand {
    /// The user grabbed the platter (mouse down / jog wheel touched).
    ScratchStart(i64),
    /// New input position while the platter is held.
    ScratchMove(i64),
    /// The user let go of the platter (mouse up / hand off the jog wheel).
    ScratchEnd,
    /// Pitch bend: input units moved since the last report, signed, + being
    /// forward.
    Nudge(i16),
    StartStop,
    ResetPitch,
    PitchUp,
    PitchDown,
    /// Absolute pitch, 1.0 = nominal speed (tempo fader).
    SetPitch(f64),
    /// Put the record waiting in the tray on this deck.
    LoadRecord,
    /// While the deck plays, jump to the cue point, if one is set. While it is
    /// stopped, put the cue point where the playhead stands.
    Cue,
    PlayheadFF,
    PlayheadRewind,
}
