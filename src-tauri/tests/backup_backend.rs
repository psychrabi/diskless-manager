pub use app_lib::{application, core, metrics, ssh_executor, state, types};
// Inside the library these handlers use the real private auth module.
mod auth {
    pub fn jwt_secret() -> &'static [u8] {
        b"test-signing-secret-at-least-32-bytes"
    }
}
mod config {
    pub(crate) use app_lib::read_settings_file;
}

#[path = "../src/api/handlers/backup.rs"]
mod backup;

// The standalone backup tests compile the handler with a fixed signing secret.
mod persistence {
    pub mod repositories {
        pub(crate) use crate::{sqlite_maintenance, user};
    }
}

#[allow(
    dead_code,
    reason = "The backup harness uses only the maintenance queries"
)]
#[path = "../src/persistence/repositories/sqlite_maintenance.rs"]
pub(crate) mod sqlite_maintenance;
#[allow(dead_code, reason = "The backup harness uses only the restore queries")]
#[path = "../src/persistence/repositories/user.rs"]
pub(crate) mod user;
