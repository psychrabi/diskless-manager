use super::offline_deletion::SystemDeletionSafety;
use super::*;

/// The database record determines which side of an interrupted assignment to retain.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct OfflineAssignment {
    pub prior: ClientStorageSpec,
    pub desired: ClientStorageSpec,
    pub staged: String,
    pub backup: String,
    pub prior_present: bool,
    pub game_selection: Vec<String>,
    pub prior_guid: Option<String>,
    pub desired_guid: Option<String>,
    /// Written size of the staged clone before any client could reach it.
    pub desired_written: Option<u64>,
}

impl OfflineAssignment {
    pub fn new(
        prior: ClientStorageSpec,
        desired: ClientStorageSpec,
        prior_present: bool,
        game_selection: Vec<String>,
    ) -> Self {
        let token = uuid::Uuid::new_v4().simple();
        Self {
            staged: format!("{}-assign-{token}", desired.dataset),
            backup: format!("{}-previous-{token}", prior.dataset),
            prior,
            desired,
            prior_present,
            game_selection,
            prior_guid: None,
            desired_guid: None,
            desired_written: None,
        }
    }

    fn validate_paths(&self) -> Result<()> {
        let prefix = format!("{}-assign-", self.desired.dataset);
        let token = self
            .staged
            .strip_prefix(&prefix)
            .context("assignment staging path is invalid")?;
        anyhow::ensure!(
            uuid::Uuid::parse_str(token).is_ok()
                && self.backup == format!("{}-previous-{token}", self.prior.dataset),
            "assignment backup path is invalid"
        );
        Ok(())
    }

    pub fn journal(&self) -> Self {
        let mut journal = self.clone();
        journal.prior.chap = None;
        journal.desired.chap = None;
        journal
    }
}

impl StorageService {
    pub(crate) fn inspect_assignment(&self, operation: &mut OfflineAssignment) -> Result<()> {
        self.inspect_assignment_with_safety(operation, &SystemDeletionSafety(self))
    }

    pub(super) fn inspect_assignment_with_safety(
        &self,
        operation: &mut OfflineAssignment,
        safety: &dyn DeletionSafety,
    ) -> Result<()> {
        self.check_assignment_with_safety(operation, safety)?;
        if operation.prior.owns_dataset() && operation.prior_present {
            operation.prior_guid = Some(self.image_backend.volume_guid(&operation.prior.dataset)?);
        }
        Ok(())
    }

    /// Stage the new clone. `measure` records its untouched size, which only a
    /// persistent client needs.
    pub(crate) fn prepare_assignment(
        &self,
        operation: &mut OfflineAssignment,
        measure: bool,
    ) -> Result<()> {
        if operation.desired.owns_dataset() {
            self.image_backend
                .clone_image(operation.desired.source.value(), &operation.staged)?;
            anyhow::ensure!(
                self.image_backend.verify(&operation.staged)?,
                "staged writeback is unavailable"
            );
            let guid = self.image_backend.volume_guid(&operation.staged)?;
            if measure {
                operation.desired_written = self
                    .measure_fresh_clone(&operation.staged)
                    .filter(|baseline| baseline.guid == guid)
                    .map(|baseline| baseline.written);
            }
            operation.desired_guid = Some(guid);
        }
        Ok(())
    }

    fn check_assignment_with_safety(
        &self,
        operation: &OfflineAssignment,
        safety: &dyn DeletionSafety,
    ) -> Result<()> {
        operation.validate_paths()?;
        let (prior, desired) = (&operation.prior, &operation.desired);
        self.validate_spec(prior)?;
        self.validate_spec(desired)?;
        anyhow::ensure!(
            prior.client_id == desired.client_id,
            "assignment changes the client identity"
        );
        anyhow::ensure!(
            !safety.target_connected(&prior.target_iqn)?,
            "client is connected"
        );
        if prior.target_iqn != desired.target_iqn {
            anyhow::ensure!(
                !self.iscsi.target_exists(&desired.target_iqn)?,
                "new assignment target already exists"
            );
        }
        if prior.owns_dataset() && operation.prior_present {
            anyhow::ensure!(
                self.image_backend.clone_origin(&prior.dataset)?.as_deref()
                    == Some(prior.source.value()),
                "existing writeback has an unexpected origin"
            );
            self.check_assignment_volume(&prior.dataset, safety)?;
        }
        anyhow::ensure!(
            self.image_backend.exists(desired.source.value())?,
            "new storage source is unavailable"
        );
        if desired.owns_dataset() && desired.dataset != prior.dataset {
            anyhow::ensure!(
                !self.image_backend.exists(&desired.dataset)?,
                "assignment destination already exists"
            );
        }
        for path in [&operation.staged, &operation.backup] {
            anyhow::ensure!(
                !self.image_backend.exists(path)?,
                "assignment staging path already exists"
            );
        }
        Ok(())
    }

    pub fn switch_assignment(&self, operation: &OfflineAssignment) -> Result<ClientStorage> {
        self.switch_assignment_with_safety(operation, &SystemDeletionSafety(self))
    }

    pub(super) fn switch_assignment_with_safety(
        &self,
        operation: &OfflineAssignment,
        safety: &dyn DeletionSafety,
    ) -> Result<ClientStorage> {
        let (prior, desired) = (&operation.prior, &operation.desired);
        operation.validate_paths()?;
        anyhow::ensure!(
            !safety.target_connected(&prior.target_iqn)?,
            "client is connected"
        );
        if prior.target_iqn != desired.target_iqn {
            anyhow::ensure!(
                !self.iscsi.target_exists(&desired.target_iqn)?,
                "new assignment target already exists"
            );
        }
        if desired.owns_dataset() {
            anyhow::ensure!(
                operation.desired_guid.as_deref()
                    == Some(self.image_backend.volume_guid(&operation.staged)?.as_str()),
                "staged writeback identity changed"
            );
        }
        if prior.owns_dataset() && operation.prior_present {
            anyhow::ensure!(
                operation.prior_guid.as_deref()
                    == Some(self.image_backend.volume_guid(&prior.dataset)?.as_str()),
                "prior writeback identity changed"
            );
            self.check_assignment_volume(&prior.dataset, safety)?;
        }
        self.remove_client_target(&prior.target_iqn, std::slice::from_ref(&prior.backstore))?;
        if prior.owns_dataset() && operation.prior_present {
            self.image_backend
                .rename(&prior.dataset, &operation.backup)?;
        }
        if desired.owns_dataset() {
            self.image_backend
                .rename(&operation.staged, &desired.dataset)?;
        }
        self.attach_assignment(desired)
    }

    /// Roll back before the client record commits, or clean up the retained prior
    /// writeback after commit. Repeated calls can resume an interrupted cleanup.
    pub fn recover_assignment(&self, operation: &OfflineAssignment, committed: bool) -> Result<()> {
        self.recover_assignment_with_safety(operation, committed, &SystemDeletionSafety(self))
    }

    pub(super) fn recover_assignment_with_safety(
        &self,
        operation: &OfflineAssignment,
        committed: bool,
        safety: &dyn DeletionSafety,
    ) -> Result<()> {
        operation.validate_paths()?;
        let (prior, desired) = (&operation.prior, &operation.desired);
        self.validate_spec(prior)?;
        self.validate_spec(desired)?;
        anyhow::ensure!(
            prior.client_id == desired.client_id,
            "assignment journal has inconsistent client identity"
        );
        let staged_exists = self.image_backend.exists(&operation.staged)?;
        let backup_exists = self.image_backend.exists(&operation.backup)?;
        if committed {
            anyhow::ensure!(
                self.image_backend.verify(&desired.dataset)?,
                "new writeback is unavailable"
            );
            if desired.owns_dataset() {
                anyhow::ensure!(
                    operation.desired_guid.as_deref()
                        == Some(self.image_backend.volume_guid(&desired.dataset)?.as_str()),
                    "new writeback identity changed"
                );
            }
            if backup_exists {
                anyhow::ensure!(
                    operation.prior_guid.as_deref()
                        == Some(self.image_backend.volume_guid(&operation.backup)?.as_str()),
                    "retained writeback identity changed"
                );
                self.destroy_assignment_volume(&operation.backup, prior.source.value(), safety)?;
            }
        } else {
            anyhow::ensure!(
                !safety.target_connected(&prior.target_iqn)?,
                "client is connected"
            );
            anyhow::ensure!(
                prior.target_iqn == desired.target_iqn
                    || !safety.target_connected(&desired.target_iqn)?,
                "client is connected to the new target"
            );
            self.remove_client_target(
                &desired.target_iqn,
                std::slice::from_ref(&desired.backstore),
            )?;
            if let Some(guid) = operation.desired_guid.as_deref() {
                if self.image_backend.exists(&desired.dataset)?
                    && self.image_backend.volume_guid(&desired.dataset)? == guid
                {
                    self.destroy_assignment_volume(
                        &desired.dataset,
                        desired.source.value(),
                        safety,
                    )?;
                }
            }
            if backup_exists {
                anyhow::ensure!(
                    operation.prior_guid.as_deref()
                        == Some(self.image_backend.volume_guid(&operation.backup)?.as_str())
                        && self
                            .image_backend
                            .clone_origin(&operation.backup)?
                            .as_deref()
                            == Some(prior.source.value()),
                    "retained writeback has an unexpected identity or origin"
                );
                self.check_assignment_volume(&operation.backup, safety)?;
                self.image_backend
                    .rename(&operation.backup, &prior.dataset)?;
            }
            if operation.prior_present {
                self.attach_assignment(prior)?;
            }
        }
        if staged_exists {
            self.destroy_assignment_volume(&operation.staged, desired.source.value(), safety)?;
        }
        Ok(())
    }

    fn attach_assignment(&self, spec: &ClientStorageSpec) -> Result<ClientStorage> {
        self.image_backend.settle_device_changes(&[&spec.dataset])?;
        let mut attached = spec.clone();
        if spec.owns_dataset() {
            attached.source = StorageSource::ExistingVolume(spec.dataset.clone());
        }
        let mut storage = self.create_client_storage(&attached)?;
        anyhow::ensure!(
            self.reconcile_client_storage(&attached)?.iscsi_present,
            "assignment target verification failed"
        );
        storage.source = spec.source.clone();
        Ok(storage)
    }

    fn check_assignment_volume(&self, dataset: &str, safety: &dyn DeletionSafety) -> Result<()> {
        self.image_backend.validate_unmounted(dataset)?;
        anyhow::ensure!(
            !safety.device_exported(&PathBuf::from(format!("/dev/zvol/{dataset}")))?,
            "writeback is exported over NVMe-oF"
        );
        Ok(())
    }

    fn destroy_assignment_volume(
        &self,
        dataset: &str,
        origin: &str,
        safety: &dyn DeletionSafety,
    ) -> Result<()> {
        anyhow::ensure!(
            self.image_backend.clone_origin(dataset)?.as_deref() == Some(origin),
            "assignment cleanup volume has an unexpected origin"
        );
        self.check_assignment_volume(dataset, safety)?;
        self.image_backend.destroy(dataset)
    }
}
