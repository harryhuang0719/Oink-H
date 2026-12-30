//! A picker is a short-lived capability for one exact set of windows. It
//! belongs to the display owner and is never serialized with named scenes.
use super::{
    ApiResult, Desktop, Duration, Error, Instant, Layout, Output, Placement, Window, cancelled, failure, scan,
    unavailable,
};
use crate::{api::ApiError, window_share::session_id};
use oink_foundation::window_share::{WindowSceneCandidate, WindowSceneLayout, valid_scene_name};

const LIFETIME: Duration = Duration::from_secs(120);

pub(super) fn expired() -> ApiError {
    unavailable("window_scene_selection: refresh the list and select the windows again")
}

pub(in crate::window_share::windows) struct Selection {
    pub(super) layout: Layout,
    generation: (u64, u64),
    expires: Instant,
    windows: Vec<(String, Window)>,
}

impl Selection {
    pub(super) fn capture(
        layout: Layout,
        generation: (u64, u64),
        candidates: impl Iterator<Item = Window>,
        current: impl Fn() -> bool,
        mut inspect: impl FnMut(&Desktop, Window) -> Result<Option<String>, Error>,
    ) -> ApiResult<(Self, Vec<WindowSceneCandidate>)> {
        let mut windows = Vec::new();
        let mut choices = Vec::<WindowSceneCandidate>::new();
        scan(
            &layout,
            candidates,
            current,
            |window| inspect(&layout.desktop, window),
            |window, _, _, name| {
                let Some(app) = name.filter(|name| valid_scene_name(name) && !name.contains(['/', '\\'])) else {
                    return Ok(false);
                };
                let ordinal = choices.iter().filter(|choice| choice.app == app).count() as u32 + 1;
                let token = session_id()?;
                windows.push((token.clone(), window));
                choices.push(WindowSceneCandidate { token, app, ordinal });
                Ok(true)
            },
        )?;
        Ok((
            Self {
                layout,
                generation,
                expires: Instant::now() + LIFETIME,
                windows,
            },
            choices,
        ))
    }

    pub(super) fn select(
        &self,
        generation: (u64, u64),
        mode: WindowSceneLayout,
        tokens: &[String],
        now: Instant,
    ) -> ApiResult<Vec<Window>> {
        if generation != self.generation || now >= self.expires || !mode.accepts(tokens.len()) {
            return Err(expired());
        }
        let mut selected = Vec::with_capacity(tokens.len());
        for token in tokens {
            let (_, window) = self.windows.iter().find(|(id, _)| id == token).ok_or_else(expired)?;
            if selected.contains(window) {
                return Err(expired());
            }
            selected.push(*window);
        }
        Ok(selected)
    }

    // Recheck *all* selected subjects, including the last one, before issuing
    // any write. AX and CG must agree with the picker frame, not a new scan.
    // Each individual move reopens that same subject and rechecks the lease.
    pub(super) fn preflight(
        &self,
        layout: &Layout,
        mode: WindowSceneLayout,
        selected: &[Window],
        current: impl Fn() -> bool,
        mut eligible: impl FnMut(Window) -> Result<(), Error>,
    ) -> ApiResult<Vec<Placement>> {
        if !self.layout.unchanged(layout) {
            return Err(expired());
        }
        let screen = layout.desktop.extension;
        let mut entries = Vec::with_capacity(selected.len());
        for (index, &window) in selected.iter().enumerate() {
            if !current() {
                return Err(cancelled());
            }
            match eligible(window) {
                Ok(()) => {}
                Err(Error::Permission) => return Err(failure(Error::Permission)),
                Err(Error::Cancelled) => return Err(cancelled()),
                Err(_) => return Err(expired()),
            }
            let frame = screen.arrangement(mode, index, selected.len()).ok_or_else(expired)?;
            entries.push(Placement {
                key: window.key,
                app: None,
                on: Output::Extension,
                visible: screen.visible,
                frame,
            });
        }
        if !current() {
            return Err(cancelled());
        }
        if Instant::now() >= self.expires {
            return Err(expired());
        }
        Ok(entries)
    }
}
