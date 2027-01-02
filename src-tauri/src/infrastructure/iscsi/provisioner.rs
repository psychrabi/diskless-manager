//! Backend-neutral contract for managing iSCSI targets.

use super::model::{
    ChapCredentials, IscsiLunState, IscsiProvisionResult, IscsiTargetSpec, IscsiTargetState,
};
use anyhow::{bail, Result};

/// Abstraction over the iSCSI/LIO provisioning layer.
///
/// `create_target()` remains idempotent and is used by reconciliation.
///
/// `create_target_transaction()` is used by application provisioning
/// when ownership information is required for safe rollback.
pub trait IscsiProvisioner: Send + Sync {
    /// Active peer addresses from this client's named ACL.
    fn active_session_peer_ips(
        &self,
        target_iqn: &str,
        client_name: &str,
    ) -> Result<Vec<std::net::IpAddr>> {
        super::reconcile::active_session_peer_ips(target_iqn, client_name)
    }
    /// Whether an initiator is connected to an existing target. State that
    /// cannot be read is an error.
    fn target_connected(&self, target_iqn: &str) -> Result<bool> {
        super::reconcile::confirmed_target_connected(target_iqn)
    }
    /// Create or reconcile the desired target configuration.
    fn create_target(&self, spec: &IscsiTargetSpec) -> Result<()>;

    /// Add or repair only the managed client's named ACL and mappings.
    /// The target and requested LUNs must already exist.
    fn ensure_initiator_acl(&self, _spec: &IscsiTargetSpec) -> Result<()> {
        Ok(())
    }

    /// Create/reconcile an iSCSI target and report resources created
    /// by this particular transaction.
    ///
    /// The default implementation preserves compatibility with other
    /// implementations of the trait. Implementations that support
    /// transactional ownership should override this method.
    fn create_target_transaction(&self, spec: &IscsiTargetSpec) -> Result<IscsiProvisionResult> {
        self.create_target(spec)?;

        Ok(IscsiProvisionResult::default())
    }

    /// Remove an iSCSI target.
    ///
    /// Backstores are deliberately preserved because a backstore may be
    /// shared or owned independently of the target.
    fn remove_target(&self, target_iqn: &str) -> Result<()>;

    /// Remove a target's LUN references and explicitly-owned backstores.
    ///
    /// The target itself is preserved. This is required when a target may
    /// contain resources owned by another client or a shared disk.
    fn remove_target_with_backstores(&self, target_iqn: &str, backstores: &[String]) -> Result<()>;

    /// Check whether an iSCSI target exists.
    fn target_exists(&self, target_iqn: &str) -> Result<bool>;

    /// Enforce (or clear with `None`) one-way CHAP on a live target.
    ///
    /// Applies immediately to new logins; existing sessions are
    /// unaffected. Used by secret rotation to avoid a full rebuild.
    fn set_chap_auth(&self, target_iqn: &str, chap: Option<&ChapCredentials>) -> Result<()>;

    /// List every LUN currently attached to a target.
    ///
    /// Used to find stale attachments (e.g. deselected game disks) that
    /// are not part of any desired spec.
    fn list_target_luns(&self, target_iqn: &str) -> Result<Vec<IscsiLunState>>;

    /// List attached backstore names without inspecting their devices.
    /// A missing target has no attachments.
    fn list_target_backstores(&self, target_iqn: &str) -> Result<Vec<String>> {
        Ok(self
            .list_target_luns(target_iqn)?
            .into_iter()
            .map(|lun| lun.backstore)
            .collect())
    }

    /// Inspect actual target state.
    fn inspect_target(&self, spec: &IscsiTargetSpec) -> Result<IscsiTargetState>;

    /// Verify the named initiator's requested file LUN mappings without changing LIO state.
    fn verify_named_file_lun_mappings(&self, _spec: &IscsiTargetSpec) -> Result<()> {
        bail!("named file LUN mapping inspection is unsupported")
    }

    /// Reconcile actual infrastructure with desired state.
    fn reconcile(&self, spec: &IscsiTargetSpec) -> Result<()>;
}
