use gpui::{App, AppContext, Context, Entity, Global};
use persistence::{
    CameraGear, DocumentStore, EyepieceGear, MountGear, OpticalReceiver, OpticalTrain,
    OpticsCatalog, PersistenceError, ResolvedOpticalTrain, TelescopeGear,
};

/// Global GPUI entity wrapper for [`OpticsModel`].
#[derive(Clone)]
pub struct GlobalOptics(pub Entity<OpticsModel>);

impl Global for GlobalOptics {}

/// Reactive optical train templates & gear library state backed by [`DocumentStore`].
pub struct OpticsModel {
    store: DocumentStore,
    catalog: OpticsCatalog,
    live_generation: u64,
}

/// Initializes [`GlobalOptics`] using the default configuration directory.
pub fn init(cx: &mut App) {
    init_with_store(DocumentStore::open_default(), cx);
}

/// Initializes [`GlobalOptics`] backed by a specific [`DocumentStore`].
pub fn init_with_store(store: DocumentStore, cx: &mut App) {
    let catalog = store.load_or_default::<OpticsCatalog>();
    let model = cx.new(|_cx| OpticsModel {
        store,
        catalog,
        live_generation: 1,
    });
    cx.set_global(GlobalOptics(model));
}

impl OpticsModel {
    pub fn catalog(&self) -> &OpticsCatalog {
        &self.catalog
    }

    pub fn trains(&self) -> &[OpticalTrain] {
        &self.catalog.trains
    }

    pub fn train(&self, id: &str) -> Option<&OpticalTrain> {
        self.catalog.train(id)
    }

    pub fn resolve_train(&self, id: &str) -> Option<ResolvedOpticalTrain> {
        self.catalog.resolve_train(id)
    }

    pub fn mounts(&self) -> &[MountGear] {
        &self.catalog.mounts
    }

    pub fn telescopes(&self) -> &[TelescopeGear] {
        &self.catalog.telescopes
    }

    pub fn cameras(&self) -> &[CameraGear] {
        &self.catalog.cameras
    }

    pub fn eyepieces(&self) -> &[EyepieceGear] {
        &self.catalog.eyepieces
    }

    pub fn live_generation(&self) -> u64 {
        self.live_generation
    }

    pub fn create_train(
        &mut self,
        name: &str,
        mount_id: Option<String>,
        telescope_id: String,
        focal_modifier: f64,
        receiver: OpticalReceiver,
        cx: &mut Context<Self>,
    ) -> String {
        let id = self
            .catalog
            .create_train(name, mount_id, telescope_id, focal_modifier, receiver)
            .id
            .clone();
        self.persist();
        self.bump_generation();
        cx.notify();
        id
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_train(
        &mut self,
        id: &str,
        name: &str,
        mount_id: Option<String>,
        telescope_id: String,
        focal_modifier: f64,
        receiver: OpticalReceiver,
        cx: &mut Context<Self>,
    ) -> Result<(), PersistenceError> {
        self.catalog
            .update_train(id, name, mount_id, telescope_id, focal_modifier, receiver)?;
        self.persist();
        self.bump_generation();
        cx.notify();
        Ok(())
    }

    pub fn duplicate_train(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, PersistenceError> {
        let new_id = self.catalog.duplicate_train(id)?.id.clone();
        self.persist();
        self.bump_generation();
        cx.notify();
        Ok(new_id)
    }

    pub fn preview_train_rotation(&mut self, id: &str, rotation_deg: f64, cx: &mut Context<Self>) {
        if self
            .catalog
            .set_train_rotation_in_memory(id, rotation_deg)
            .is_ok()
        {
            self.bump_generation();
            cx.notify();
        }
    }

    pub fn commit_train_rotation(&mut self, id: &str, rotation_deg: f64, cx: &mut Context<Self>) {
        if self.catalog.commit_train_rotation(id, rotation_deg).is_ok() {
            self.persist();
            self.bump_generation();
            cx.notify();
        }
    }

    pub fn delete_train(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        match self.catalog.delete_train(id) {
            Ok(()) => {
                self.persist();
                self.bump_generation();
                cx.notify();
                true
            }
            Err(err) => {
                tracing::warn!("Failed to delete optical train {id:?}: {err}");
                false
            }
        }
    }

    pub fn upsert_mount(&mut self, mount: MountGear, cx: &mut Context<Self>) -> String {
        let id = self.catalog.upsert_mount(mount).id.clone();
        self.persist();
        self.bump_generation();
        cx.notify();
        id
    }

    pub fn delete_mount(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        match self.catalog.delete_mount(id) {
            Ok(()) => {
                self.persist();
                self.bump_generation();
                cx.notify();
                true
            }
            Err(err) => {
                tracing::warn!("Failed to delete mount {id:?}: {err}");
                false
            }
        }
    }

    pub fn upsert_telescope(&mut self, scope: TelescopeGear, cx: &mut Context<Self>) -> String {
        let id = self.catalog.upsert_telescope(scope).id.clone();
        self.persist();
        self.bump_generation();
        cx.notify();
        id
    }

    pub fn delete_telescope(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        match self.catalog.delete_telescope(id) {
            Ok(true) => {
                self.persist();
                self.bump_generation();
                cx.notify();
                true
            }
            Ok(false) => false,
            Err(err) => {
                tracing::warn!("Failed to delete telescope {id:?}: {err}");
                false
            }
        }
    }

    pub fn upsert_camera(&mut self, cam: CameraGear, cx: &mut Context<Self>) -> String {
        let id = self.catalog.upsert_camera(cam).id.clone();
        self.persist();
        self.bump_generation();
        cx.notify();
        id
    }

    pub fn delete_camera(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        match self.catalog.delete_camera(id) {
            Ok(true) => {
                self.persist();
                self.bump_generation();
                cx.notify();
                true
            }
            Ok(false) => false,
            Err(err) => {
                tracing::warn!("Failed to delete camera {id:?}: {err}");
                false
            }
        }
    }

    pub fn upsert_eyepiece(&mut self, ep: EyepieceGear, cx: &mut Context<Self>) -> String {
        let id = self.catalog.upsert_eyepiece(ep).id.clone();
        self.persist();
        self.bump_generation();
        cx.notify();
        id
    }

    pub fn delete_eyepiece(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        match self.catalog.delete_eyepiece(id) {
            Ok(true) => {
                self.persist();
                self.bump_generation();
                cx.notify();
                true
            }
            Ok(false) => false,
            Err(err) => {
                tracing::warn!("Failed to delete eyepiece {id:?}: {err}");
                false
            }
        }
    }

    fn bump_generation(&mut self) {
        self.live_generation = self.live_generation.wrapping_add(1);
    }

    fn persist(&self) {
        let store = self.store.clone();
        let catalog = self.catalog.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                if let Err(err) = store.save(&catalog) {
                    tracing::warn!("Failed to persist optics catalog: {err}");
                }
            });
        } else if let Err(err) = store.save(&catalog) {
            tracing::warn!("Failed to persist optics catalog: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    #[gpui::test]
    fn optics_model_crud_and_rotation_preview(cx: &mut TestAppContext) {
        let store = DocumentStore::in_memory();
        let store_for_init = store.clone();

        cx.update(|cx| {
            init_with_store(store_for_init, cx);
        });

        let model = cx.read(|cx| cx.global::<GlobalOptics>().0.clone());
        model.read_with(cx, |m, _| {
            assert_eq!(m.trains().len(), 3);
            assert!(m.resolve_train("neq6-ts80-eos7d").is_some());
        });

        let dup_id = model.update(cx, |m, cx| {
            m.duplicate_train("neq6-ts80-eos7d", cx).expect("duplicate")
        });

        let gen_before = model.read_with(cx, |m, _| m.live_generation());
        model.update(cx, |m, cx| {
            m.preview_train_rotation(&dup_id, 42.5, cx);
        });
        model.read_with(cx, |m, _| {
            assert!(m.live_generation() > gen_before);
            match m.train(&dup_id).unwrap().receiver {
                OpticalReceiver::Camera { rotation_deg, .. } => {
                    assert!((rotation_deg - 42.5).abs() < 1e-9);
                }
                _ => panic!("expected camera"),
            }
        });

        model.update(cx, |m, cx| {
            m.commit_train_rotation(&dup_id, 90.0, cx);
        });
        let persisted: OpticsCatalog = store.load().unwrap();
        assert_eq!(persisted.trains.len(), 4);

        let deleted = model.update(cx, |m, cx| m.delete_train(&dup_id, cx));
        assert!(deleted);
        model.read_with(cx, |m, _| {
            assert_eq!(m.trains().len(), 3);
        });
    }
}
