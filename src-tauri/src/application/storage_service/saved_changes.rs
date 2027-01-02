use super::*;
pub use crate::domain::storage::CloneBaseline;

impl StorageService {
    /// Measure a clone that no client has ever been able to reach.
    ///
    /// Without a measurement the client later counts as having saved changes,
    /// so a failure is logged and does not stop the operation making the clone.
    pub(super) fn measure_fresh_clone(&self, dataset: &str) -> Option<CloneBaseline> {
        self.measure_clone(dataset)
            .inspect_err(|error| {
                tracing::warn!(dataset, "could not measure a fresh client clone: {error:#}");
            })
            .ok()
    }

    /// Flushes first: ZFS counts a write only once it reached the pool.
    fn measure_clone(&self, dataset: &str) -> Result<CloneBaseline> {
        self.image_backend.flush(dataset)?;
        // A snapshot of the clone restarts its `written` count.
        anyhow::ensure!(
            !self.image_backend.has_snapshots(dataset)?,
            "client clone has snapshots of its own"
        );
        self.read_clone(dataset)
    }

    fn read_clone(&self, dataset: &str) -> Result<CloneBaseline> {
        Ok(CloneBaseline {
            guid: self.image_backend.volume_guid(dataset)?,
            written: self.image_backend.written(dataset)?,
        })
    }

    /// Create a new client's storage and, with `measure`, return the baseline
    /// of its disk, taken before the disk is first exported.
    pub fn create_measured_client_storage(
        &self,
        spec: &ClientStorageSpec,
        measure: bool,
    ) -> Result<(ClientStorage, Option<CloneBaseline>)> {
        let StorageSource::Snapshot(snapshot) = &spec.source else {
            return Ok((self.create_client_storage(spec)?, None));
        };
        if !measure {
            return Ok((self.create_client_storage(spec)?, None));
        }
        self.validate_spec(spec)?;
        self.make_client_clone(snapshot, &spec.dataset)?;
        let baseline = self.measure_fresh_clone(&spec.dataset);
        // Client-owned, so a failed export removes the clone again.
        let mut existing = spec.clone();
        existing.source = StorageSource::ExistingClientVolume(spec.dataset.clone());
        let mut storage = self.create_client_storage(&existing)?;
        storage.source = spec.source.clone();
        Ok((storage, baseline))
    }

    /// Check that an offline client's disk holds nothing beyond `baseline`.
    pub fn ensure_unchanged(&self, dataset: &str, baseline: &CloneBaseline) -> Result<()> {
        anyhow::ensure!(
            self.image_backend.exists(dataset)?,
            "'{dataset}' is missing"
        );
        // A mount on the server could hold writes that a flush does not see.
        self.image_backend.validate_unmounted(dataset)?;
        let now = self.measure_clone(dataset)?;
        anyhow::ensure!(
            now.guid == baseline.guid,
            "'{dataset}' is not the clone that was measured"
        );
        anyhow::ensure!(
            now.written <= baseline.written,
            "'{dataset}' was written since it was made"
        );
        Ok(())
    }

    /// Record a new game clone's baseline as a property of the clone.
    ///
    /// This can run during a boot, so it does not flush. That is safe: a value
    /// that is too low only makes the clone count as changed.
    pub(super) fn record_game_baseline(&self, clone: &str) {
        let recorded = self.read_clone(clone).and_then(|baseline| {
            let value = format!("{}:{}", baseline.guid, baseline.written);
            self.zfs_set_props(clone, &[(Self::GAME_BASELINE_PROP, &value)])
        });
        if let Err(error) = recorded {
            tracing::warn!(clone, "could not measure a fresh game clone: {error:#}");
        }
    }

    /// [`Self::ensure_unchanged`] for a game clone. The working copy of an open
    /// update session always counts as changed.
    pub fn ensure_game_clone_unchanged(&self, clone: &GameCloneRecord) -> Result<()> {
        let dataset = &clone.clone_dataset;
        anyhow::ensure!(!clone.update_session, "'{dataset}' has an open game update");
        let recorded = self
            .zfs_get_prop(dataset, Self::GAME_BASELINE_PROP)?
            .with_context(|| format!("'{dataset}' was not measured when it was made"))?;
        let (guid, written) = recorded
            .split_once(':')
            .context("game clone baseline is invalid")?;
        let baseline = CloneBaseline {
            guid: guid.to_owned(),
            written: written.parse()?,
        };
        self.ensure_unchanged(dataset, &baseline)
    }

    /// A client's existing game clones other than those of `wanted` masters.
    pub fn game_clones_except(
        &self,
        client_id: &str,
        wanted: &[String],
    ) -> Result<Vec<GameCloneRecord>> {
        let wanted: Vec<String> = wanted
            .iter()
            .map(|master| game_clone_dataset(client_id, master))
            .collect();
        let mut clones = Vec::new();
        for record in self.list_game_clones()? {
            if record.client_id == client_id
                && !wanted.contains(&record.clone_dataset)
                && self.image_backend.exists(&record.clone_dataset)?
            {
                clones.push(record);
            }
        }
        Ok(clones)
    }
}
