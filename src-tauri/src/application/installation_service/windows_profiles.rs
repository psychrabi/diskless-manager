//! Windows profiles of running installations.
//!
//! The installer needs the account password in readable form, once. It is kept
//! in memory only, never in the database or its backups. A restarted server
//! stops every unfinished installation anyway, so nothing is lost by that.

use crate::{
    domain::WindowsProfile, persistence::repositories::installation::InstallationRepository,
};
use anyhow::Result;
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

#[derive(Default)]
pub(crate) struct WindowsProfiles(Mutex<HashMap<String, WindowsProfile>>);

impl WindowsProfiles {
    fn profiles(&self) -> MutexGuard<'_, HashMap<String, WindowsProfile>> {
        // Every change is a single map operation, so the map is always valid.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn remember(&self, session_id: &str, profile: WindowsProfile) {
        self.profiles().insert(session_id.to_owned(), profile);
    }

    pub(super) fn forget(&self, session_id: &str) {
        self.profiles().remove(session_id);
    }

    /// The answer file, while the session may still install. WinPE can restart
    /// and ask again, so reading it does not remove it.
    pub(super) fn answer_file(&self, session_id: &str) -> Option<String> {
        self.profiles()
            .get(session_id)
            .map(WindowsProfile::answer_file)
    }

    /// Drop the profiles of all sessions that can no longer start an installer.
    pub(super) async fn forget_finished(&self, sessions: &InstallationRepository) -> Result<()> {
        let ids = self.profiles().keys().cloned().collect::<Vec<_>>();
        for id in ids {
            let needed = sessions.get(&id).await?.is_some_and(|session| {
                matches!(
                    session.state.as_str(),
                    "preparing" | "waiting" | "installing" | "adapting"
                )
            });
            if !needed {
                self.forget(&id);
            }
        }
        Ok(())
    }
}
