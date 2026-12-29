use super::{ApiResult, MAX_PEERS, Memory, Placement, cancelled, read_private, unavailable, valid_scope};
use oink_foundation::{
    storage::atomic_write,
    window_share::{MAX_SCENE_WINDOWS, MAX_WINDOW_SCENES, WindowScene, valid_scene_name, valid_session_id},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use unicode_casefold::UnicodeCaseFold;

// Bounded across *all* pairings. Unlike the disposable resume cache, a
// named scene is never evicted to make room for another membership.
const MAX_BYTES: usize = 1024 * 1024;
const STORAGE: &str = "window_scene_storage: cannot safely read or write the Mac's window scenes";
const LIMIT: &str = "window_scene_limit: remove a scene before saving another";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scene {
    id: String,
    name: String,
    windows: Vec<Placement>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    scope: String,
    scenes: Vec<Scene>,
}

impl Pair {
    fn valid(&self) -> bool {
        valid_scope(&self.scope)
            && (1..=MAX_WINDOW_SCENES).contains(&self.scenes.len())
            && self.scenes.iter().enumerate().all(|(i, scene)| {
                valid_session_id(&scene.id)
                    && valid_scene_name(&scene.name)
                    && !self.scenes[..i]
                        .iter()
                        .any(|s| s.id == scene.id || s.name.case_fold().eq(scene.name.case_fold()))
                    && (1..=MAX_SCENE_WINDOWS).contains(&scene.windows.len())
                    && scene
                        .windows
                        .iter()
                        .enumerate()
                        .all(|(j, entry)| entry.valid() && !scene.windows[..j].iter().any(|w| w.key == entry.key))
            })
    }
}

fn read(path: &Path) -> ApiResult<Option<Vec<u8>>> {
    let parent = fs::symlink_metadata(path.parent().expect("scene file has a data directory"))
        .map_err(|_| unavailable(STORAGE))?;
    // SAFETY: geteuid has no preconditions.
    let owner = unsafe { libc::geteuid() };
    if !parent.is_dir() || parent.uid() != owner || parent.mode() & 0o022 != 0 {
        return Err(unavailable(STORAGE));
    }
    read_private(path, MAX_BYTES).map_err(|_| unavailable(STORAGE))
}

pub(super) struct Store {
    path: PathBuf,
    original: Option<Vec<u8>>,
    pairs: Vec<Pair>,
    mine: usize,
}

impl Store {
    pub fn open(memory: &Memory) -> ApiResult<Self> {
        let path = memory.path.with_file_name("window-scenes-v1.json");
        let original = read(&path)?;
        let mut pairs: Vec<Pair> = match &original {
            Some(bytes) => serde_json::from_slice(bytes).map_err(|_| unavailable(STORAGE))?,
            None => Vec::new(),
        };
        if pairs.len() > MAX_PEERS
            || pairs
                .iter()
                .enumerate()
                .any(|(i, row)| !row.valid() || pairs[..i].iter().any(|other| other.scope == row.scope))
        {
            return Err(unavailable(STORAGE));
        }
        let mine = pairs
            .iter()
            .position(|row| row.scope == memory.scope)
            .unwrap_or_else(|| {
                pairs.push(Pair {
                    scope: memory.scope.clone(),
                    scenes: Vec::new(),
                });
                pairs.len() - 1
            });
        Ok(Self {
            path,
            original,
            pairs,
            mine,
        })
    }

    fn scenes(&self) -> &[Scene] {
        &self.pairs[self.mine].scenes
    }

    fn find(&self, id: &str) -> ApiResult<usize> {
        self.scenes()
            .iter()
            .position(|scene| scene.id == id)
            .ok_or_else(|| unavailable("window_scene_missing: the selected scene no longer exists"))
    }

    fn name(&self, name: &str, except: Option<usize>) -> ApiResult<String> {
        let name = name.trim();
        if !valid_scene_name(name) {
            return Err(unavailable(
                "window_scene_name: choose a scene name of 1 to 32 characters",
            ));
        }
        if self
            .scenes()
            .iter()
            .enumerate()
            .any(|(i, scene)| Some(i) != except && scene.name.case_fold().eq(name.case_fold()))
        {
            return Err(unavailable(
                "window_scene_exists: a scene with that name already exists",
            ));
        }
        Ok(name.to_owned())
    }

    pub fn list(&self) -> Vec<WindowScene> {
        self.scenes()
            .iter()
            .map(|scene| {
                let screens = scene
                    .windows
                    .iter()
                    .enumerate()
                    .filter(|(i, w)| !scene.windows[..*i].iter().any(|entry| entry.on == w.on))
                    .count();
                WindowScene {
                    id: scene.id.clone(),
                    name: scene.name.clone(),
                    windows: scene.windows.len() as u32,
                    screens: screens as u32,
                }
            })
            .collect()
    }

    pub fn placements(&self, id: &str) -> ApiResult<&[Placement]> {
        Ok(&self.scenes()[self.find(id)?].windows)
    }

    pub fn save(&mut self, name: &str, capture: impl FnOnce() -> ApiResult<Vec<Placement>>) -> ApiResult<()> {
        let name = self.name(name, None)?;
        if self.pairs.len() > MAX_PEERS || self.scenes().len() == MAX_WINDOW_SCENES {
            return Err(unavailable(LIMIT));
        }
        let id = super::super::super::session_id().map_err(|_| unavailable(STORAGE))?;
        let windows = capture()?;
        self.pairs[self.mine].scenes.push(Scene { id, name, windows });
        Ok(())
    }

    pub fn update(&mut self, id: &str, capture: impl FnOnce() -> ApiResult<Vec<Placement>>) -> ApiResult<()> {
        let i = self.find(id)?;
        self.pairs[self.mine].scenes[i].windows = capture()?;
        Ok(())
    }

    pub fn rename(&mut self, id: &str, name: &str) -> ApiResult<()> {
        let i = self.find(id)?;
        let name = self.name(name, Some(i))?;
        self.pairs[self.mine].scenes[i].name = name;
        Ok(())
    }

    pub fn delete(&mut self, id: &str) -> ApiResult<()> {
        let i = self.find(id)?;
        self.pairs[self.mine].scenes.remove(i);
        Ok(())
    }

    pub fn commit(mut self, active: impl Fn() -> bool) -> ApiResult<()> {
        if self.scenes().is_empty() {
            self.pairs.remove(self.mine);
        } else if !self.pairs[self.mine].valid() {
            return Err(unavailable(STORAGE));
        }
        let bytes = serde_json::to_vec(&self.pairs).map_err(|_| unavailable(STORAGE))?;
        // The source owner serializes jobs. Still refuse to overwrite a file
        // replaced, exposed or damaged during a potentially slow AX capture.
        if bytes.len() > MAX_BYTES || read(&self.path)? != self.original {
            return Err(unavailable(STORAGE));
        }
        if !active() {
            return Err(cancelled());
        }
        atomic_write(&self.path, &bytes).map_err(|_| unavailable(STORAGE))
    }
}
