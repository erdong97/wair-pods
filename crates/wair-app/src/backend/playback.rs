//! Audio and the control session can fail independently. Checks are read-only.
//! Only the separate, explicit reconnect action may request stereo playback.
use super::{Arc, Core, Session, get, lock};
use std::thread;
use std::time::Duration;
use wair_win::audio::{self, RenderFormat};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Playback {
    Remote,
    NoOutput,
    Checking,
    Reconnecting,
    Disconnected,
    OtherOutput,
    Silent,
    VoiceBusy,
    Format(Option<u32>),
    Available,
    Unknown,
}

#[derive(Default)]
pub(super) struct Check {
    generation: u64,
    result: Option<(u64, Playback)>,
}

impl Check {
    pub(super) fn clear(&mut self) {
        self.generation += 1;
        self.result = None;
    }

    pub(super) fn for_pair(&self, attached: Option<u64>) -> Option<Playback> {
        self.result.filter(|(a, _)| Some(*a) == attached).map(|(_, p)| p)
    }

    fn begin(&mut self, address: u64, repair: bool) -> Option<u64> {
        let previous = self.for_pair(Some(address));
        if matches!(previous, Some(Playback::Checking | Playback::Reconnecting))
            || (repair && previous != Some(Playback::Disconnected)) { return None; }
        self.clear();
        self.result = Some((address, if repair { Playback::Reconnecting } else { Playback::Checking }));
        Some(self.generation)
    }

    fn finish(&mut self, generation: u64, address: u64, result: Playback) {
        if self.generation == generation { self.result = Some((address, result)); }
    }
}

fn inspect(address: u64) -> std::io::Result<Playback> {
    match audio::stereo_endpoint_active(address)? {
        Some(false) => return Ok(Playback::Disconnected),
        None => return Ok(Playback::Unknown),
        Some(true) => {}
    }
    if !audio::is_default_output(address)? { return Ok(Playback::OtherOutput); }
    if audio::stereo_silent(address)? { return Ok(Playback::Silent); }
    Ok(match audio::check_render_format(address)? {
        RenderFormat::Mismatch { link_rates, .. } => Playback::Format(link_rates.first().copied()),
        RenderFormat::NoEndpoint => Playback::Unknown,
        RenderFormat::Ok { .. } => Playback::Available,
    })
}

impl Core {
    pub(super) fn voice_idle(&self, session: &Session) -> bool {
        !session.call_audio()
            && self.media().is_some_and(|m| !m.mic.hands_free_in_use() && !m.mic.capturing())
            && matches!(audio::hands_free_mic_in_use(session.address()), Ok(false))
    }

    // Allow the delayed Hands-Free policy to settle. Never repage a pair on a timer.
    pub(super) fn watch_playback(&self, address: u64) {
        let mut check = lock(&self.playback);
        check.clear();
        let generation = check.generation;
        let _ = thread::Builder::new().name("render-check".into()).spawn(move || {
            thread::sleep(Duration::from_secs(12));
            let Some(core) = get() else { return };
            if lock(&core.playback).generation != generation { return; }
            let Some(session) = core.session().filter(|s| s.address() == address) else { return };
            if !core.voice_idle(&session) { return; }
            let Ok(issue @ (Playback::Disconnected | Playback::Format(_))) = inspect(address) else { return };
            lock(&core.playback).finish(generation, address, issue);
            core.mark();
        });
    }

    pub(super) fn output_changed(&self) {
        use audio::RouteIssue;
        let mut route = lock(&self.route);
        match audio::output_route() {
            Ok((issue, ids)) => {
                crate::logging::diagnostic(&format!("default render{ids} issue={issue:?}"));
                *route = issue.map(|i| match i {
                    RouteIssue::Remote => Playback::Remote,
                    RouteIssue::Missing => Playback::NoOutput,
                });
            }
            Err(e) => {
                crate::logging::diagnostic(&format!("render lookup failed: {e}"));
                *route = None;
            }
        }
        drop(route);
        let mut check = lock(&self.playback);
        if !matches!(check.result, Some((_, Playback::Checking | Playback::Reconnecting))) {
            check.clear();
        }
        drop(check);
        self.mark();
    }

    pub fn dismiss_route(&self) {
        *lock(&self.route) = None;
        self.mark();
    }

    pub fn dismiss_playback(&self) {
        lock(&self.playback).clear();
        self.mark();
    }

    pub fn check_playback(self: &Arc<Self>, address: u64, repair: bool) {
        let Some(session) = self.session().filter(|s| s.address() == address) else { return };
        let Some(generation) = lock(&self.playback).begin(address, repair) else { return };
        self.mark();
        self.spawn("check-playback", move |core, rt| {
            let same = || rt.manager.control_ready() && rt.manager.disconnecting() != Some(address)
                && rt.manager.session().is_some_and(|s| Arc::ptr_eq(&s, &session))
                && lock(&core.playback).generation == generation;
            let check = || -> std::io::Result<Playback> {
                if !core.voice_idle(&session) { return Ok(Playback::VoiceBusy); }
                let found = inspect(address)?;
                if !repair || found != Playback::Disconnected { return Ok(found); }
                if !core.voice_idle(&session) || !same() { return Ok(Playback::VoiceBusy); }
                audio::reconnect_stereo(address)?;
                for _ in 0..10 {
                    thread::sleep(Duration::from_millis(400));
                    if !same() || !core.voice_idle(&session) { return Ok(Playback::VoiceBusy); }
                    if audio::stereo_endpoint_active(address)? == Some(true) { return inspect(address); }
                }
                inspect(address)
            };
            let result = check().unwrap_or_else(|e| {
                log::warn!("playback check failed: {e}");
                Playback::Unknown
            });
            if same() {
                if !repair && result == Playback::Available {
                    crate::sounds::play_test_sound();
                }
                lock(&core.playback).finish(generation, address, result);
            } else {
                let mut state = lock(&core.playback);
                if state.generation == generation { state.clear(); }
            }
            core.mark();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_requires_a_confirmed_missing_endpoint_for_the_same_pair() {
        let mut check = Check::default();
        assert!(check.begin(1, true).is_none());
        for state in [Playback::Silent, Playback::OtherOutput, Playback::Available, Playback::VoiceBusy, Playback::Unknown] {
            check.finish(0, 1, state);
            assert!(check.begin(1, true).is_none());
        }
        check.finish(0, 1, Playback::Disconnected);
        assert!(check.begin(2, true).is_none());
        assert!(check.begin(1, true).is_some());
        assert!(check.begin(1, true).is_none());
        assert!(check.begin(1, false).is_none());
    }

    #[test]
    fn late_checks_cannot_overwrite_a_new_session_or_a_manual_check() {
        let mut check = Check::default();
        let current = check.begin(1, false).unwrap();
        check.finish(0, 1, Playback::Disconnected);
        assert_eq!(check.for_pair(Some(1)), Some(Playback::Checking));
        check.clear();
        check.finish(current, 1, Playback::Disconnected);
        assert_eq!(check.for_pair(Some(1)), None);
    }
}
