//! Show host — the `.owb` show behind the plugin shell.
//!
//! [`ShowHost`] owns the loaded show: the original `.owb` text (so the plugin state can
//! save it back verbatim) and an [`owb_project::ShowRuntime`] built on the **host** clock
//! ([`RuntimeClock::Host`]). It is pure logic — no `nih_plug` types and no host calls — so
//! every rule here is testable without a CLAP host.
//!
//! # Transport
//!
//! [`ShowHost::feed_transport`] is the block-start hook: it reports the host transport
//! (`playing`, `pos_beats`, `bpm`) through [`ShowRuntime::set_host_transport`], turns the
//! play/pause edges into `transport_start` / `transport_stop`, then calls
//! [`ShowRuntime::beat_now`] so quantised actions come due on the host's own beat. When no
//! `.owb` is loaded it is a no-op and returns `false`; the audio path keeps passing
//! through untouched.
//!
//! # Scene requests
//!
//! `ShowRuntime` has no "scene by name" method; its public verbs are `on_osc` / `on_midi`
//! plus the getters. [`ShowHost::request_scene`] therefore uses the runtime's own OSC
//! verb `/owb/session/scene/<name>` with the trigger table's scene default quantise
//! ([`owb_project::trigger::table_default`] = `NextBar`), so the show's quantise rule —
//! not a plugin-side one — decides when the scene lands.
//!
//! # Inputs
//!
//! The show's trigger table is reachable through [`ShowHost::handle_midi`] and
//! [`ShowHost::handle_osc`]: both forward one message to the runtime with the desk default
//! [`Quantise::NextBar`] and then land due actions with `beat_now(0.0)`, exactly the way
//! [`ShowHost::feed_transport`] lands them. `handle_osc` is the host-less door (the CLI
//! already speaks OSC); no socket lives here. The plugin's audio callback calls
//! `handle_midi` for the host's `NoteEvent`s under the same non-blocking `try_lock` as the
//! transport feed.
//!
//! # Realtime note
//!
//! `feed_transport` and the input doors are called from the audio callback. Steady-state
//! blocks with no due action allocate nothing, but a quantised scene launch or an accepted
//! trigger grows the runtime's control log and compiles the scene engine (allocations inside
//! `ShowRuntime::beat_now` / `process_scene_requests`), and `request_scene` formats an
//! address string. Flagged for ; the caller guards the host with a non-blocking
//! `try_lock` so a host-thread state load cannot stall the audio callback.

use owb_control::midi::MidiMsg;
use owb_control::osc::OscMessage;
use owb_project::{parse_project, Quantise, ShowClock as RuntimeClock, ShowRuntime, TriggerAction};

use crate::clock::ShowClock;

/// The loaded show runtime plus the `.owb` text it came from.
#[derive(Debug)]
pub struct ShowHost {
    /// The runtime playing the show, absent until an `.owb` loads successfully.
    runtime: Option<ShowRuntime>,
    /// The exact `.owb` text last loaded (the source for state save).
    owb_json: Option<String>,
    /// Last transport report fed to the runtime, for the `feed_transport` change signal.
    /// Initialised to the host runtime's fresh state (stopped at beat 0, project bpm).
    last_transport: Option<(bool, f64, f64)>,
}

// SAFETY: `ShowHost` is only reachable through the `Arc<Mutex<ShowHost>>` shared by the
// plugin shell and its host params, so at most one thread accesses it at a time. The
// inner `owb_project::ShowRuntime` is `!Send` only because `owb_graph::Plan` stores
// `Box<dyn Module>` without a `Send` bound; every built-in module is plain owned data.
// `owb-graph` is outside this slice's write scope, so the marker is asserted here.
unsafe impl Send for ShowHost {}

impl Default for ShowHost {
    fn default() -> Self {
        Self::new()
    }
}

impl ShowHost {
    /// An empty host: no show loaded, `feed_transport` is a no-op.
    pub fn new() -> Self {
        Self {
            runtime: None,
            owb_json: None,
            last_transport: None,
        }
    }

    /// Parse `text` as a `.owb` project and build a host-clock runtime for it.
    ///
    /// The parse and runtime construction both happen before anything is replaced: an
    /// invalid document leaves the previously loaded show (if any) untouched.
    pub fn load_owb(&mut self, text: &str) -> Result<(), String> {
        let project = parse_project(text)?;
        let bpm = project.bpm;
        let runtime = ShowRuntime::new(project, RuntimeClock::Host)?;
        self.runtime = Some(runtime);
        self.owb_json = Some(text.to_string());
        self.last_transport = Some((false, 0.0, bpm));
        Ok(())
    }

    /// The exact `.owb` text last loaded successfully, for state save.
    pub fn owb_json(&self) -> Option<&str> {
        self.owb_json.as_deref()
    }

    /// `true` once an `.owb` has loaded.
    pub fn is_loaded(&self) -> bool {
        self.runtime.is_some()
    }

    /// Feed one block's clock (from s5-02's [`ShowClock`], at the block start).
    ///
    /// Calls `set_host_transport`, applies the `transport_start` / `transport_stop`
    /// transitions on the play and pause edges, then advances the runtime's quantise rail
    /// with `beat_now`. Returns `true` when the report changed the runtime's state (a
    /// play/pause edge, or a different playing/position/tempo report); `false` when no
    /// `.owb` is loaded, the clock is unusable, or the report is unchanged.
    pub fn feed_transport(&mut self, clock: &ShowClock) -> bool {
        let previous = self.last_transport;
        let Some(runtime) = self.runtime.as_mut() else {
            return false;
        };
        if !clock.beat.is_finite() || !(clock.tempo_bpm.is_finite() && clock.tempo_bpm > 0.0) {
            return false;
        }
        let playing = clock.playing;
        let pos_beats = clock.beat.max(0.0);
        let bpm = clock.tempo_bpm;
        let was_playing = runtime.is_playing(0.0);
        let changed = previous != Some((playing, pos_beats, bpm)) || was_playing != playing;

        if playing && !was_playing {
            // Host play edge: start (rewind) then report the block-start position so the
            // runtime's hidden rail advances to the host's beat on the next `beat_now`.
            runtime.transport_start(0.0);
            if runtime.set_host_transport(true, pos_beats, bpm).is_err() {
                return false;
            }
        } else if !playing && was_playing {
            // Host pause edge: report stopped, then stop (freeze the beat where it is).
            if runtime.set_host_transport(false, pos_beats, bpm).is_err() {
                return false;
            }
            runtime.transport_stop(0.0);
        } else if runtime.set_host_transport(playing, pos_beats, bpm).is_err() {
            return false;
        }

        // Land due quantised actions and scene launches on this block's beat.
        let _ = runtime.beat_now(0.0);
        self.last_transport = Some((playing, pos_beats, bpm));
        changed
    }

    /// Request the scene called `name` through the runtime's `/owb/session/scene/<name>`
    /// verb, at the trigger table's scene quantise (`NextBar`).
    ///
    /// A missing/unknown scene is rejected before anything is queued; the runtime's own
    /// pending-action rail decides when the launch lands.
    pub fn request_scene(&mut self, name: &str) -> Result<(), String> {
        let Some(runtime) = self.runtime.as_mut() else {
            return Err("show: no .owb loaded".to_string());
        };
        if runtime.project().scene(name).is_none() {
            return Err(format!("show: unknown scene {name:?}"));
        }
        let quantise = owb_project::trigger::table_default(
            &TriggerAction::Scene(name.to_string()),
            Quantise::NextBar,
        );
        let msg = OscMessage {
            address: format!("/owb/session/scene/{name}"),
            args: Vec::new(),
        };
        if runtime.on_osc(&msg, 0.0, quantise) {
            Ok(())
        } else {
            Err(format!("show: scene {name:?} was not accepted"))
        }
    }

    /// Feed one MIDI message through the show's trigger table (`Quantise::NextBar` desk
    /// default), then land due actions with `beat_now(0.0)` like `feed_transport` does.
    ///
    /// Returns `true` when the host-visible show state changed: the runtime's control log
    /// grew (a trigger row accepted a firing or a momentary release), or the scene state
    /// changed (`requested_scene()` / `current_scene()` differ, or the scene generation
    /// advanced when a queued launch landed). With no `.owb` loaded, an unbound note/CC or
    /// an otherwise inert message it returns `false`. No allocation is made by the
    /// change check (a small non-cryptographic digest of the scene name, no `String`
    /// snapshot).
    pub fn handle_midi(&mut self, msg: &MidiMsg, at_secs: f64) -> bool {
        let Some(runtime) = self.runtime.as_mut() else {
            return false;
        };
        let before = show_state(runtime);
        runtime.on_midi(msg, at_secs, Quantise::NextBar);
        let _ = runtime.beat_now(0.0);
        show_state(runtime) != before
    }

    /// Feed one OSC message through the runtime (`Quantise::NextBar`), then land due
    /// actions with `beat_now(0.0)` like `feed_transport` does.
    ///
    /// This is the host-less door for the same runtime the plugin drives (the CLI already
    /// has `owb osc`); no OSC socket is opened here. Returns `true` when the runtime
    /// accepted/dispatched the message (`ShowRuntime::on_osc`'s `bool`) or when the
    /// host-visible state changed while landing due actions (see [`Self::handle_midi`]).
    pub fn handle_osc(&mut self, msg: &OscMessage, at_secs: f64) -> bool {
        let Some(runtime) = self.runtime.as_mut() else {
            return false;
        };
        let before = show_state(runtime);
        let accepted = runtime.on_osc(msg, at_secs, Quantise::NextBar);
        let _ = runtime.beat_now(0.0);
        accepted || show_state(runtime) != before
    }

    /// The scene playing now (once its launch point has landed), if any.
    pub fn current_scene(&self) -> Option<&str> {
        self.runtime
            .as_ref()
            .and_then(|runtime| runtime.current_scene())
    }

    /// The scene the trigger engine last switched to, if any (may lead `current_scene`
    /// by the scene's launch resolution).
    pub fn requested_scene(&self) -> Option<&str> {
        self.runtime
            .as_ref()
            .and_then(|runtime| runtime.requested_scene())
    }

    /// `true` while the runtime's host transport is playing.
    pub fn is_playing(&self) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|runtime| runtime.is_playing(0.0))
    }

    /// The rendered beat now (`None` while stopped or with no show loaded).
    ///
    /// Mutates the runtime only as `beat_now` does (applies due quantised actions); the
    /// plugin's `process` calls `feed_transport` instead.
    pub fn beat_now(&mut self) -> Result<Option<f64>, String> {
        match self.runtime.as_mut() {
            Some(runtime) => runtime.beat_now(0.0),
            None => Ok(None),
        }
    }
}

/// A cheap, allocation-free snapshot of the host-visible show state for the input doors'
/// `bool` returns: accepted-trigger log length, scene generation and a digest of the
/// requested/current scene names (the name bytes are hashed, never cloned).
fn show_state(runtime: &ShowRuntime) -> (usize, Option<u64>, Option<u64>, Option<u64>) {
    fn digest(name: Option<&str>) -> Option<u64> {
        name.map(|name| {
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            for byte in name.bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash
        })
    }
    (
        runtime.control_log().len(),
        digest(runtime.requested_scene()),
        digest(runtime.current_scene()),
        runtime.scene_generation(),
    )
}
